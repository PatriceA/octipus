//! Windows: which windows count when looking for a full-screen app, and how
//! the pet's own is styled. Apart from the system's calls, so that they are
//! tested on every system.

/// `GWL_EXSTYLE` bits, as `winuser.h` numbers them.
const WS_EX_TRANSPARENT: u32 = 0x0000_0020;
const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const WS_EX_APPWINDOW: u32 = 0x0004_0000;
const WS_EX_NOACTIVATE: u32 = 0x0800_0000;

/// The shell's windows, which may cover a display without being an app: the
/// desktop behind the icons, the taskbars, Start and Search, Alt+Tab and Task
/// View.
const SHELL_CLASSES: [&str; 9] = [
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Windows.UI.Core.CoreWindow",
    "XamlExplorerHostIslandWindow",
    "MultitaskingViewFrame",
    "ForegroundStaging",
    "TaskSwitcherWnd",
];

/// Whether a visible window is a program's own, not the shell's and not an
/// overlay (a tool window, one that lets clicks through or never takes focus).
pub fn is_app(class: &str, extended_style: u32) -> bool {
    extended_style & (WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) == 0
        && !SHELL_CLASSES.contains(&class)
}

/// The pet's style as a tool window: not in Alt+Tab, not on the taskbar.
pub fn tool_window(extended_style: u32) -> u32 {
    (extended_style | WS_EX_TOOLWINDOW) & !WS_EX_APPWINDOW
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_surfaces_and_overlays_are_not_apps() {
        assert!(is_app("Chrome_WidgetWin_1", 0));
        assert!(is_app("UnityWndClass", WS_EX_APPWINDOW));
        for class in SHELL_CLASSES {
            assert!(!is_app(class, 0), "{class}");
        }
        for style in [WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_EX_NOACTIVATE] {
            assert!(!is_app("CEF-OSC-WIDGET", style), "{style:#x}");
        }
    }

    #[test]
    fn the_pet_is_a_tool_window() {
        let topmost = 0x0000_0008;
        let style = tool_window(topmost | WS_EX_APPWINDOW | WS_EX_NOACTIVATE);
        assert_eq!(style, topmost | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE);
    }
}
