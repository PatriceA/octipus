//! macOS: the windows on screen, and which are full-screen, from the window
//! list. Bounds, layers and opacity need no permission from the user; window
//! titles, which would, are not read.
//!
//! With the menu bar and the Dock both set to hide, a zoomed window has a
//! full-screen window's bounds and counts as one.

use objc2_core_foundation::{
    CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowLayer, CGDisplayBounds, CGError,
    CGGetActiveDisplayList, CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo,
    CGWindowListOption,
};

use super::{Limits, Rect, Shown};

/// The window layer of the menu bar, and of ordinary windows.
const MENU_BAR_LAYER: i64 = 24;
const APP_LAYER: i64 = 0;
/// The most a full-screen window leaves free above it: the camera notch.
const NOTCH: f64 = 50.0;
const MAX_DISPLAYS: usize = 16;
/// A window fainter than this is not seen.
const FAINT: f64 = 0.01;

pub fn limits() -> Limits {
    Limits {
        placed: true,
        sees_fullscreen: true,
    }
}

struct Listed {
    layer: i64,
    bounds: CGRect,
}

/// The windows on screen, front first.
fn windows() -> Vec<Listed> {
    let options =
        CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let Some(list) = CGWindowListCopyWindowInfo(options, kCGNullWindowID) else {
        return Vec::new();
    };
    // SAFETY: the window list is an array of dictionaries with string keys and
    // CF values.
    let list = unsafe { list.cast_unchecked::<CFDictionary<CFString, CFType>>() };
    list.iter().filter_map(|window| listed(&window)).collect()
}

fn listed(window: &CFDictionary<CFString, CFType>) -> Option<Listed> {
    // SAFETY: the system's constant keys, valid for the whole run.
    let (layer_key, bounds_key, alpha_key) =
        unsafe { (kCGWindowLayer, kCGWindowBounds, kCGWindowAlpha) };
    let alpha = window
        .get(alpha_key)?
        .downcast_ref::<CFNumber>()?
        .as_f64()?;
    if alpha <= FAINT {
        return None;
    }
    let layer = window
        .get(layer_key)?
        .downcast_ref::<CFNumber>()?
        .as_i64()?;
    let bounds: CFRetained<CFType> = window.get(bounds_key)?;
    let bounds = bounds.downcast_ref::<CFDictionary>()?;
    let mut rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(0.0, 0.0));
    // SAFETY: `bounds` is the dictionary the list gives for a window's bounds,
    // and `rect` a local the call fills.
    unsafe { CGRectMakeWithDictionaryRepresentation(Some(bounds), &mut rect) }.then_some(Listed {
        layer,
        bounds: rect,
    })
}

fn displays() -> Vec<CGRect> {
    let mut ids = [0u32; MAX_DISPLAYS];
    let mut count = 0u32;
    // SAFETY: `ids` holds as many as the call is told, and `count` is a local.
    let result =
        unsafe { CGGetActiveDisplayList(MAX_DISPLAYS as u32, ids.as_mut_ptr(), &mut count) };
    if result != CGError::Success {
        return Vec::new();
    }
    ids.iter()
        .take(count as usize)
        .map(|id| CGDisplayBounds(*id))
        .collect()
}

/// Whether `window` fills `display`. Under a notch a full-screen window starts
/// below it, where a zoomed window starts too: the menu bar tells them apart.
fn fills(window: CGRect, display: CGRect, menu_bar: bool) -> bool {
    let top = window.origin.y - display.origin.y;
    let right = |r: CGRect| r.origin.x + r.size.width;
    let bottom = |r: CGRect| r.origin.y + r.size.height;
    window.origin.x <= display.origin.x
        && right(window) >= right(display)
        && bottom(window) >= bottom(display)
        && (top <= 0.0 || (top <= NOTCH && !menu_bar))
}

fn starts_on(window: CGRect, display: CGRect) -> bool {
    window.origin.x >= display.origin.x
        && window.origin.x < display.origin.x + display.size.width
        && window.origin.y >= display.origin.y
        && window.origin.y < display.origin.y + display.size.height
}

pub struct Front;

impl Front {
    pub fn new() -> Self {
        Self
    }

    /// The window is opaque on a Mac.
    pub fn composited(&mut self) -> bool {
        false
    }

    /// The ordinary windows on screen, front first.
    pub fn windows(&mut self) -> Vec<Shown> {
        let windows = windows();
        let displays = displays();
        windows
            .iter()
            .filter(|w| w.layer == APP_LAYER)
            .map(|window| {
                let fullscreen = displays.iter().any(|&display| {
                    let menu_bar = windows
                        .iter()
                        .any(|w| w.layer == MENU_BAR_LAYER && starts_on(w.bounds, display));
                    fills(window.bounds, display, menu_bar)
                });
                Shown {
                    at: Rect {
                        x: window.bounds.origin.x.round() as i32,
                        y: window.bounds.origin.y.round() as i32,
                        width: window.bounds.size.width.round() as i32,
                        height: window.bounds.size.height.round() as i32,
                    },
                    fullscreen,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
        CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
    }

    #[test]
    fn a_full_screen_window_is_told_from_a_zoomed_one() {
        let display = rect(0.0, 0.0, 1512.0, 982.0);
        assert!(fills(display, display, false));
        let below_notch = rect(0.0, 37.0, 1512.0, 945.0);
        assert!(fills(below_notch, display, false));
        assert!(!fills(below_notch, display, true));
        // Above the Dock.
        assert!(!fills(rect(0.0, 37.0, 1512.0, 875.0), display, true));
    }
}
