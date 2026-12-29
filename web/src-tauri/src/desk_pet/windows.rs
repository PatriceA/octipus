//! Windows: the windows on screen, and which are full-screen. Full-screen means
//! a program's window covers its whole display, the taskbar included, and is
//! not a maximized window.

use std::mem::size_of;

use tauri::WebviewWindow;
use windows_sys::core::BOOL;
use windows_sys::Win32::Foundation::{GetLastError, SetLastError, HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetShellWindow, GetWindowLongW, GetWindowRect, IsIconic,
    IsWindowVisible, IsZoomed, SetWindowLongW, GWL_EXSTYLE, GWL_STYLE, WS_CAPTION,
};

use super::{windows_rules, Limits, Rect, Shown};

pub fn limits() -> Limits {
    Limits {
        placed: true,
        sees_fullscreen: true,
    }
}

/// Make the pet's window a tool window, which Alt+Tab leaves out. Tao writes
/// the whole style again only when one of its own window flags changes, and
/// none does after the window is made.
pub fn keep_out_of_switchers(window: &WebviewWindow) -> tauri::Result<()> {
    let handle = window.hwnd()?.0 as HWND;
    // SAFETY: the handle is the live window's. A failure leaves the last error
    // set, which is cleared first to tell it from a style of zero.
    unsafe {
        let style = GetWindowLongW(handle, GWL_EXSTYLE) as u32;
        SetLastError(0);
        let before = SetWindowLongW(
            handle,
            GWL_EXSTYLE,
            windows_rules::tool_window(style) as i32,
        );
        if before == 0 && GetLastError() != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
    }
    Ok(())
}

pub struct Front;

impl Front {
    pub fn new() -> Self {
        Self
    }

    pub fn composited(&mut self) -> bool {
        true
    }

    /// The programs' windows on screen, front first.
    pub fn windows(&mut self) -> Vec<Shown> {
        let mut windows: Vec<Shown> = Vec::new();
        // SAFETY: `collect` gets the list's address back, and the call ends
        // before the list is used.
        let listed =
            unsafe { EnumWindows(Some(collect), std::ptr::addr_of_mut!(windows) as LPARAM) };
        if listed == 0 {
            log::warn!(
                "could not list the windows for the desk pet: {}",
                std::io::Error::last_os_error()
            );
        }
        windows
    }
}

unsafe extern "system" fn collect(window: HWND, list: LPARAM) -> BOOL {
    // SAFETY: `list` is the vector `windows` passed in, alive during the call.
    let list = unsafe { &mut *(list as *mut Vec<Shown>) };
    list.extend(shown(window));
    1
}

/// The window, if it is a program's and on screen.
fn shown(window: HWND) -> Option<Shown> {
    // SAFETY: `window` was just listed by the system; a stale one makes these
    // calls answer no.
    let (style, extended) = unsafe {
        if window == GetShellWindow() || IsWindowVisible(window) == 0 || IsIconic(window) != 0 {
            return None;
        }
        (
            GetWindowLongW(window, GWL_STYLE) as u32,
            GetWindowLongW(window, GWL_EXSTYLE) as u32,
        )
    };
    let mut name = [0u16; 64];
    // SAFETY: the buffer's length is passed with it.
    let length = unsafe { GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) };
    let class = String::from_utf16_lossy(&name[..length.max(0) as usize]);
    if !windows_rules::is_app(&class, extended) || cloaked(window) {
        return None;
    }
    let mut at = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `at` is a local the call fills.
    if unsafe { GetWindowRect(window, &mut at) } == 0 {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        rcMonitor: at,
        rcWork: at,
        dwFlags: 0,
    };
    // SAFETY: `info` has its size set, as the call asks.
    let known = unsafe {
        GetMonitorInfoW(
            MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST),
            &mut info,
        )
    };
    // A maximized window with a title bar covers the display when the taskbar
    // hides itself.
    // SAFETY: as above.
    let maximized = unsafe { IsZoomed(window) } != 0 && style & WS_CAPTION == WS_CAPTION;
    Some(Shown {
        at: Rect {
            x: at.left,
            y: at.top,
            width: at.right - at.left,
            height: at.bottom - at.top,
        },
        fullscreen: known != 0 && !maximized && covers(at, info.rcMonitor),
    })
}

/// Hidden by the system though "visible": on another virtual desktop, or a
/// suspended store app.
fn cloaked(window: HWND) -> bool {
    let mut cloaked = 0u32;
    // SAFETY: the attribute is a 32-bit value, and its size is passed.
    let answer = unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED as u32,
            std::ptr::addr_of_mut!(cloaked).cast(),
            size_of::<u32>() as u32,
        )
    };
    answer >= 0 && cloaked != 0
}

fn covers(window: RECT, display: RECT) -> bool {
    window.left <= display.left
        && window.top <= display.top
        && window.right >= display.right
        && window.bottom >= display.bottom
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_window_over_the_taskbar_too_covers_the_display() {
        let display = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert!(covers(display, display));
        assert!(!covers(
            RECT {
                bottom: 1040,
                ..display
            },
            display
        ));
    }
}
