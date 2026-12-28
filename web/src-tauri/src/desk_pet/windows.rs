//! Windows: which window is full-screen. Full-screen means the front window
//! covers its whole display, the taskbar included, and is neither the desktop
//! nor a maximized window.

use std::mem::size_of;

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetClassNameW, GetForegroundWindow, GetShellWindow, GetWindowLongW, GetWindowRect, IsIconic,
    IsWindowVisible, IsZoomed, GWL_STYLE, WS_CAPTION,
};

use super::{Limits, Rect};

pub fn limits() -> Limits {
    Limits {
        placed: true,
        sees_fullscreen: true,
    }
}

pub struct Front;

impl Front {
    pub fn new() -> Self {
        Self
    }

    pub fn composited(&mut self) -> bool {
        true
    }

    pub fn fullscreen(&mut self) -> Option<Rect> {
        // SAFETY: takes nothing; a null result is checked.
        let window = unsafe { GetForegroundWindow() };
        if window.is_null() || !is_app(window) {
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
        if known == 0 || !covers(at, info.rcMonitor) {
            return None;
        }
        Some(Rect {
            x: at.left,
            y: at.top,
            width: at.right - at.left,
            height: at.bottom - at.top,
        })
    }
}

fn covers(window: RECT, display: RECT) -> bool {
    window.left <= display.left
        && window.top <= display.top
        && window.right >= display.right
        && window.bottom >= display.bottom
}

/// A program's window that could be full-screen.
fn is_app(window: HWND) -> bool {
    // SAFETY: `window` was just returned by the system; a stale one makes these
    // calls answer no.
    unsafe {
        if window == GetShellWindow() || IsWindowVisible(window) == 0 || IsIconic(window) != 0 {
            return false;
        }
        // A maximized window with a title bar covers the display when the
        // taskbar hides itself.
        let style = GetWindowLongW(window, GWL_STYLE) as u32;
        if IsZoomed(window) != 0 && style & WS_CAPTION == WS_CAPTION {
            return false;
        }
    }
    let mut name = [0u16; 32];
    // SAFETY: the buffer's length is passed with it.
    let length = unsafe { GetClassNameW(window, name.as_mut_ptr(), name.len() as i32) };
    let class = String::from_utf16_lossy(&name[..length.max(0) as usize]);
    // The desktop behind the icons.
    !matches!(class.as_str(), "Progman" | "WorkerW")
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
