//! The quick-ask panel: a small window at the bottom of the screen that a
//! global shortcut opens over whatever you are doing. Hold the keys to talk,
//! tap them to type, drop files on it to ask about them. The window is the `/quick-ask` page of the web app
//! (`web/app/quick-ask`); this side owns the shortcut and the window.

use std::sync::atomic::{AtomicBool, Ordering};

use tauri::webview::{PermissionKind, PermissionResponse};
use tauri::{
    AppHandle, Emitter as _, Manager, PhysicalPosition, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder,
};
use tauri_plugin_global_shortcut::{GlobalShortcutExt as _, ShortcutState};

pub const LABEL: &str = "quick-ask";
/// Alt+Shift+Space (Option+Shift+Space on a Mac): free in the common editors
/// and browsers, which take most Ctrl+Shift combinations.
pub const SHORTCUT: &str = "Alt+Shift+Space";
// GTK makes no undecorated window shorter than 200.
const SIZE: (f64, f64) = (400.0, 200.0);
/// Space below the panel, in logical pixels.
const MARGIN: f64 = 48.0;

/// Whether the shortcut is down, for a page that loads after the press.
#[derive(Default)]
pub struct Held(AtomicBool);

/// Register or release the shortcut. Fails when another program holds it, and
/// on Linux outside X11.
pub fn set_shortcut(app: &AppHandle, on: bool) -> Result<(), String> {
    let shortcuts = app.global_shortcut();
    if !on {
        return match shortcuts.is_registered(SHORTCUT) {
            true => shortcuts.unregister(SHORTCUT).map_err(|e| e.to_string()),
            false => Ok(()),
        };
    }
    shortcuts
        .on_shortcut(SHORTCUT, |app, _shortcut, event| match event.state {
            ShortcutState::Pressed => press(app),
            ShortcutState::Released => release(app),
        })
        .map_err(|e| e.to_string())
}

fn press(app: &AppHandle) {
    app.state::<Held>().0.store(true, Ordering::SeqCst);
    let existing = app.get_webview_window(LABEL);
    let opened = match &existing {
        Some(window) => Ok(window.clone()),
        None => create(app),
    };
    let window = match opened {
        Ok(window) => window,
        Err(e) => {
            log::warn!("could not open the quick-ask panel: {e}");
            return;
        }
    };
    reveal(app, &window);
    // A new window asks with `quick_ask_held` once its page listens.
    if existing.is_some() {
        emit(app, "quick-ask:press");
    }
}

/// Shows the panel without taking the keyboard from the program in use.
fn reveal(app: &AppHandle, window: &WebviewWindow) {
    for result in [
        window.set_focusable(false),
        place(app, window),
        window.show(),
    ] {
        if let Err(e) = result {
            log::warn!("could not show the quick-ask panel: {e}");
        }
    }
}

fn release(app: &AppHandle) {
    app.state::<Held>().0.store(false, Ordering::SeqCst);
    emit(app, "quick-ask:release");
}

fn emit(app: &AppHandle, event: &str) {
    if let Err(e) = app.emit_to(LABEL, event, ()) {
        log::warn!("could not tell the quick-ask panel about {event}: {e}");
    }
}

fn create(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("quick-ask".into()))
        .title("Octipus quick ask")
        .inner_size(SIZE.0, SIZE.1)
        .resizable(false)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .visible(false)
        .focused(false)
        .focusable(false)
        // On a Mac the first click on an inactive window is otherwise eaten.
        .accept_first_mouse(true)
        // Tauri's own handler would keep dropped files from the page.
        .disable_drag_drop_handler()
        // Holding the shortcut is the request to use the microphone here.
        .on_permission_request(|_, kind| match kind {
            PermissionKind::Microphone => PermissionResponse::Allow,
            _ => PermissionResponse::Default,
        })
        .build()
}

/// Bottom centre of the display the pointer is on.
fn place(app: &AppHandle, window: &WebviewWindow) -> tauri::Result<()> {
    let cursor = app.cursor_position()?;
    let monitor = match app.monitor_from_point(cursor.x, cursor.y)? {
        Some(monitor) => Some(monitor),
        None => app.primary_monitor()?,
    };
    let Some(monitor) = monitor else {
        return Ok(());
    };
    let area = monitor.work_area();
    let (x, y) = bottom_centre(
        (area.position.x, area.position.y),
        (area.size.width, area.size.height),
        monitor.scale_factor(),
    );
    window.set_position(PhysicalPosition::new(x, y))
}

/// Where the panel's top left corner goes, in physical pixels.
fn bottom_centre(origin: (i32, i32), size: (u32, u32), scale: f64) -> (i32, i32) {
    let (width, height) = (SIZE.0 * scale, (SIZE.1 + MARGIN) * scale);
    let x = f64::from(origin.0) + (f64::from(size.0) - width) / 2.0;
    let y = f64::from(origin.1) + f64::from(size.1) - height;
    (x.round() as i32, y.round() as i32)
}

fn hide(app: &AppHandle) -> Result<(), String> {
    match app.get_webview_window(LABEL) {
        Some(window) => window
            .hide()
            .map_err(|e| format!("could not hide the panel: {e}")),
        None => Ok(()),
    }
}

/// Closes the panel's window; the next press makes a new one. A hidden window
/// would otherwise keep the app running after the main one is closed.
pub fn discard(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(LABEL) {
        if let Err(e) = window.destroy() {
            log::warn!("could not close the quick-ask panel: {e}");
        }
    }
}

/// Whether the shortcut is still down.
#[tauri::command]
pub fn quick_ask_held(held: tauri::State<'_, Held>) -> bool {
    held.0.load(Ordering::SeqCst)
}

#[tauri::command]
pub fn quick_ask_hide(app: AppHandle) -> Result<(), String> {
    hide(&app)
}

/// Show the hidden panel again: it has something to say.
#[tauri::command]
pub fn quick_ask_show(app: AppHandle) -> Result<(), String> {
    let window = app
        .get_webview_window(LABEL)
        .ok_or("the panel is not open")?;
    reveal(&app, &window);
    Ok(())
}

/// Give the panel the keyboard, for typing.
#[tauri::command]
pub fn quick_ask_focus(app: AppHandle) -> Result<(), String> {
    let window = app
        .get_webview_window(LABEL)
        .ok_or("the panel is not open")?;
    window
        .set_focusable(true)
        .and_then(|()| window.set_focus())
        .map_err(|e| format!("could not focus the panel: {e}"))
}

/// Bring the main window forward on the conversation the panel asked in.
#[tauri::command]
pub fn quick_ask_open(app: AppHandle, session: Option<String>) -> Result<(), String> {
    hide(&app)?;
    crate::companion::show_main(&app);
    app.emit_to(crate::companion::MAIN_WINDOW, "quick-ask:open", session)
        .map_err(|e| format!("could not open the conversation: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_panel_sits_at_the_bottom_centre_of_its_display() {
        assert_eq!(bottom_centre((0, 0), (1920, 1080), 1.0), (760, 832));
        // A second display to the left, at double density.
        assert_eq!(bottom_centre((-2560, 0), (2560, 1440), 2.0), (-1680, 944));
    }
}
