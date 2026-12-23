// The menu bar item: the connection's state (polled from status.json, which
// the network thread writes via `config::write_status`), the link it runs
// over, a running transfer with its Cancel, and the app's few commands. The
// main config fields have a window of their own (`settings.rs`), the rest is
// edited in config.json.

use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::Duration;

use mwb_protocol::config;
use tao::event::Event;
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};

use crate::windows_keys;
use tray_icon::{Icon, TrayIconBuilder};

/// A double-headed arrow (↔) — a simple, unambiguous "bridges two machines"
/// glyph, drawn as plain geometry rather than a real vector asset (no
/// designer/asset pipeline in this project). Rendered as a **template**
/// image (`with_icon_as_template`, macOS-only in tray-icon) so AppKit
/// recolors it to match the menu bar's current light/dark appearance and
/// the selected/highlighted state itself, the way every other menu bar
/// icon behaves — a plain RGBA icon would stay a flat black shape
/// regardless of appearance, which looks visibly wrong next to system
/// icons. Only the alpha channel matters for a template image; RGB is set
/// to black by convention.
///
/// While disconnected from the menu, a slash crosses it out, with a clear
/// gap on each side so it reads against the arrow.
fn bridge_icon(disconnected: bool) -> Icon {
    const SIZE: i32 = 36;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    let mut set = |x: i32, y: i32| {
        if x < 0 || y < 0 || x >= SIZE || y >= SIZE {
            return;
        }
        let idx = ((y * SIZE + x) * 4) as usize;
        rgba[idx + 3] = 255; // alpha only — RGB stays 0 (black), per template-image convention
    };

    let center_y = SIZE / 2;
    let shaft_half = 2;
    let margin = 3;
    let head_len = 10;
    let head_half_max = 6;

    // Shaft, between the two arrowheads.
    for x in (margin + head_len)..(SIZE - margin - head_len) {
        for dy in -shaft_half..=shaft_half {
            set(x, center_y + dy);
        }
    }
    // Left arrowhead: tip at the left margin, widening rightward.
    for i in 0..head_len {
        let x = margin + i;
        let half = (i * head_half_max) / head_len;
        for dy in -half..=half {
            set(x, center_y + dy);
        }
    }
    // Right arrowhead: mirror of the left.
    for i in 0..head_len {
        let x = SIZE - margin - 1 - i;
        let half = (i * head_half_max) / head_len;
        for dy in -half..=half {
            set(x, center_y + dy);
        }
    }

    if disconnected {
        // From the top right to the bottom left corner.
        let (x0, y0, x1, y1) = (SIZE as f32 - 5.0, 4.0, 5.0, SIZE as f32 - 4.0);
        let (dx, dy) = (x1 - x0, y1 - y0);
        let len = (dx * dx + dy * dy).sqrt();
        for y in 0..SIZE {
            for x in 0..SIZE {
                let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                let t = ((px - x0) * dx + (py - y0) * dy) / (len * len);
                if !(0.0..=1.0).contains(&t) {
                    continue;
                }
                let dist = ((px - x0) * dy - (py - y0) * dx).abs() / len;
                let idx = ((y * SIZE + x) * 4) as usize;
                if dist <= 1.8 {
                    rgba[idx + 3] = 255;
                } else if dist <= 4.0 {
                    rgba[idx + 3] = 0;
                }
            }
        }
    }

    Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).expect("valid fixed-size RGBA buffer")
}

fn tooltip(disconnected: bool) -> &'static str {
    if disconnected { "MWB Mac Bridge (disconnected)" } else { "MWB Mac Bridge" }
}

fn status_line() -> String {
    if crate::is_disconnected() {
        return "Disconnected (choose Connect to resume)".to_string();
    }
    match config::read_status() {
        Some(s) if s.connected => format!("Connected to {}", s.peer),
        Some(s) => format!("Status: {}", s.detail),
        None => "Status: starting...".to_string(),
    }
}

fn open_config() {
    let path = config::config_path();
    crate::open(&["-t", &path.to_string_lossy()]);
}

/// Saves one of the menu's switches into config.json, keeping every other
/// field (and any the user added by hand) exactly as it was.
fn save_switch(field: &str, on: bool) {
    let path = config::config_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&text) else {
        eprintln!("(tray: config.json didn't parse, not saving {field})");
        return;
    };
    if let Some(obj) = value.as_object_mut() {
        obj.insert(field.to_string(), serde_json::Value::Bool(on));
    }
    if let Ok(body) = serde_json::to_string_pretty(&value) {
        if let Err(e) = config::write_whole(&path, &(body + "\n")) {
            eprintln!("(tray: couldn't save {field}: {e})");
        }
    }
}

/// The LaunchAgent's label (see packaging/install.sh).
const LAUNCH_AGENT: &str = "com.alanone.mwb-mac-bridge";

pub fn restart_app() {
    crate::leave();
    // Under the LaunchAgent, launchd starts the app again after an exit that
    // isn't clean (KeepAlive's SuccessfulExit is false, so Quit's clean exit
    // stays quit). A copy started here would be killed with the job's
    // process group anyway.
    if std::env::var("XPC_SERVICE_NAME").is_ok_and(|name| name == LAUNCH_AGENT) {
        std::process::exit(1);
    }
    if let Ok(exe) = std::env::current_exe() {
        let _ = Command::new(exe).spawn();
    }
    std::process::exit(0);
}

fn connection_toggle_text(disconnected: bool) -> &'static str {
    if disconnected { "Connect" } else { "Disconnect" }
}

pub fn run() {
    let mut event_loop = EventLoopBuilder::new().build();
    // `LSUIElement=true` in Info.plist alone isn't enough — tao's own
    // NSApplication setup defaults to `NSApplicationActivationPolicyRegular`
    // regardless (confirmed live, 2026-09-22: the packaged .app still showed
    // a Dock icon despite the Info.plist setting), overriding it. This is
    // the actual switch that keeps a pure menu-bar utility out of the Dock
    // and app switcher — must be called before `run()`.
    event_loop.set_activation_policy(ActivationPolicy::Accessory);

    let menu = Menu::new();
    let status_item = MenuItem::new(status_line(), false, None);
    // The network thread loads the saved setting into ENABLED at startup;
    // read the config directly here so the checkmark is right even before
    // that has happened.
    let config = config::load_config();
    let windows_keys_on = config.as_ref().is_none_or(|c| c.windows_keys);
    windows_keys::ENABLED.store(windows_keys_on, Ordering::Relaxed);
    let windows_keys_item = CheckMenuItem::new("Windows-Style Keys", true, windows_keys_on, None);
    if config.is_some_and(|c| !c.clipboard_sync) {
        crate::clipboard::set_sync(false);
    }
    let clipboard_item = CheckMenuItem::new("Clipboard sync", true, crate::clipboard::sync_on(), None);
    let link_item = MenuItem::new(crate::link_line().unwrap_or_default(), false, None);
    let disconnected = crate::is_disconnected();
    let reconnect_item = MenuItem::new("Reconnect Now", !disconnected, None);
    // Stops Windows from sending the cursor here (e.g. while someone else
    // uses the PC) until Connect, even across restarts.
    let disconnect_item = MenuItem::new(connection_toggle_text(disconnected), true, None);
    let settings_item = MenuItem::new("Settings...", true, None);
    let edit_config_item = MenuItem::new("Edit Config...", true, None);
    let restart_item = MenuItem::new("Restart App", true, None);
    let quit_item = MenuItem::new("Quit", true, None);
    // Shown (above "Reconnect Now") only while a transfer runs.
    let transfer_item = MenuItem::new("", false, None);
    let cancel_transfer_item = MenuItem::new("Cancel Transfer", true, None);
    let mut transfer_shown = false;
    menu.append(&status_item).unwrap();
    menu.append(&link_item).unwrap();
    menu.append(&reconnect_item).unwrap();
    menu.append(&disconnect_item).unwrap();
    menu.append(&PredefinedMenuItem::separator()).unwrap();
    menu.append(&windows_keys_item).unwrap();
    menu.append(&clipboard_item).unwrap();
    menu.append(&PredefinedMenuItem::separator()).unwrap();
    menu.append(&settings_item).unwrap();
    menu.append(&edit_config_item).unwrap();
    menu.append(&restart_item).unwrap();
    menu.append(&PredefinedMenuItem::separator()).unwrap();
    menu.append(&quit_item).unwrap();

    let tray_icon = TrayIconBuilder::new()
        .with_icon(bridge_icon(disconnected))
        .with_icon_as_template(true)
        .with_tooltip(tooltip(disconnected))
        .with_menu(Box::new(menu.clone()))
        .build()
        .expect("failed to create the menu bar status item");

    let menu_channel = MenuEvent::receiver();
    let windows_keys_id = windows_keys_item.id().clone();
    let clipboard_id = clipboard_item.id().clone();
    let edit_config_id = edit_config_item.id().clone();
    let settings_id = settings_item.id().clone();
    let reconnect_id = reconnect_item.id().clone();
    let disconnect_id = disconnect_item.id().clone();
    let restart_id = restart_item.id().clone();
    let quit_id = quit_item.id().clone();
    let cancel_transfer_id = cancel_transfer_item.id().clone();

    event_loop.run(move |event, _elwt, control_flow| {
        // Faster while a transfer's progress is showing.
        let every = if transfer_shown { Duration::from_millis(500) } else { Duration::from_secs(2) };
        *control_flow = ControlFlow::WaitUntil(std::time::Instant::now() + every);

        if let Event::NewEvents(_) = event {
            status_item.set_text(status_line());
            link_item.set_text(crate::link_line().unwrap_or_default());
            // Set elsewhere too, from config.json.
            if clipboard_item.is_checked() != crate::clipboard::sync_on() {
                clipboard_item.set_checked(crate::clipboard::sync_on());
            }
            // The transfer's line and Cancel in the menu, and its
            // percentage next to the icon.
            let progress = crate::companion::link().and_then(|l| mwb_protocol::companion::progress_line(&l.transfers.active(), "Windows"));
            match progress {
                Some((line, pct)) => {
                    transfer_item.set_text(line);
                    tray_icon.set_title(Some(format!("{pct}%")));
                    if !transfer_shown {
                        let _ = menu.insert(&transfer_item, 2);
                        let _ = menu.insert(&cancel_transfer_item, 3);
                        transfer_shown = true;
                    }
                }
                None if transfer_shown => {
                    tray_icon.set_title(None::<String>);
                    let _ = menu.remove(&transfer_item);
                    let _ = menu.remove(&cancel_transfer_item);
                    transfer_shown = false;
                }
                None => {}
            }
        }

        if let Ok(event) = menu_channel.try_recv() {
            if event.id == windows_keys_id {
                let on = windows_keys_item.is_checked();
                windows_keys::ENABLED.store(on, Ordering::Relaxed);
                save_switch("windows_keys", on);
            } else if event.id == clipboard_id {
                let on = clipboard_item.is_checked();
                crate::clipboard::set_sync(on);
                save_switch("clipboard_sync", on);
                println!("{} [clipboard] {}, as asked from the menu bar.", crate::timestamp(), if on { "Syncing again" } else { "Paused" });
            } else if event.id == edit_config_id {
                open_config();
            } else if event.id == settings_id {
                if let Some(mtm) = objc2::MainThreadMarker::new() {
                    crate::settings::show(mtm);
                }
            } else if event.id == cancel_transfer_id {
                if let Some(link) = crate::companion::link() {
                    link.cancel_all();
                }
            } else if event.id == reconnect_id {
                crate::reconnect_now();
            } else if event.id == restart_id {
                restart_app();
            } else if event.id == disconnect_id {
                let disconnected = !crate::is_disconnected();
                crate::set_disconnected(disconnected);
                disconnect_item.set_text(connection_toggle_text(disconnected));
                reconnect_item.set_enabled(!disconnected);
                let _ = tray_icon.set_icon(Some(bridge_icon(disconnected)));
                tray_icon.set_icon_as_template(true);
                let _ = tray_icon.set_tooltip(Some(tooltip(disconnected)));
                status_item.set_text(status_line());
            } else if event.id == quit_id {
                crate::quit();
            }
        }
    });
}
