//! Linux: the windows on screen, asked of the X server.
//!
//! Under Wayland no program may ask about another's windows, or put its own on
//! top or at a chosen place. There only a full-screen X program (XWayland, many
//! games) with the focus is seen.

use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

use super::{Limits, Rect, Shown};

pub fn limits() -> Limits {
    let native = !wayland(
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        std::env::var("GDK_BACKEND").ok().as_deref(),
    );
    Limits {
        // Through XWayland the compositor takes the window's wishes.
        placed: native,
        sees_fullscreen: std::env::var_os("WAYLAND_DISPLAY").is_none(),
    }
}

/// Whether the app's windows are Wayland ones.
fn wayland(display: bool, gdk_backend: Option<&str>) -> bool {
    display && !gdk_backend.is_some_and(|backends| backends.starts_with("x11"))
}

struct Server {
    x: RustConnection,
    root: Window,
    active: Atom,
    stacking: Atom,
    current_desktop: Atom,
    desktop: Atom,
    state: Atom,
    fullscreen: Atom,
    minimised: Atom,
    kind: Atom,
    /// Window types that are furniture, not a program's window.
    furniture: [Atom; 3],
    /// The selection a compositing manager of this screen holds.
    compositor: Atom,
}

/// The longest list read from a window property.
const MOST: u32 = 4096;

/// Whether a listed window is there for the user to see: not minimised, not a
/// panel or the desktop, and on the workspace shown (`u32::MAX`: on all).
fn on_show(minimised: bool, furniture: bool, on: Option<u32>, current: Option<u32>) -> bool {
    !minimised
        && !furniture
        && match (on, current) {
            (Some(on), Some(current)) => on == current || on == u32::MAX,
            _ => true,
        }
}

impl Server {
    fn connect() -> Option<Self> {
        let (x, screen) = x11rb::connect(None).ok()?;
        let root = x.setup().roots.get(screen)?.root;
        let atom = |name: &str| {
            Some(
                x.intern_atom(false, name.as_bytes())
                    .ok()?
                    .reply()
                    .ok()?
                    .atom,
            )
        };
        let active = atom("_NET_ACTIVE_WINDOW")?;
        let stacking = atom("_NET_CLIENT_LIST_STACKING")?;
        let current_desktop = atom("_NET_CURRENT_DESKTOP")?;
        let desktop = atom("_NET_WM_DESKTOP")?;
        let state = atom("_NET_WM_STATE")?;
        let fullscreen = atom("_NET_WM_STATE_FULLSCREEN")?;
        let minimised = atom("_NET_WM_STATE_HIDDEN")?;
        let kind = atom("_NET_WM_WINDOW_TYPE")?;
        let furniture = [
            atom("_NET_WM_WINDOW_TYPE_DESKTOP")?,
            atom("_NET_WM_WINDOW_TYPE_DOCK")?,
            atom("_NET_WM_WINDOW_TYPE_NOTIFICATION")?,
        ];
        let compositor = atom(&format!("_NET_WM_CM_S{screen}"))?;
        Some(Self {
            x,
            root,
            active,
            stacking,
            current_desktop,
            desktop,
            state,
            fullscreen,
            minimised,
            kind,
            furniture,
            compositor,
        })
    }

    fn values(&self, window: Window, property: Atom, kind: AtomEnum) -> Option<Vec<u32>> {
        let reply = self
            .x
            .get_property(false, window, property, kind, 0, MOST)
            .ok()?
            .reply()
            .ok()?;
        let values = reply.value32()?.collect();
        Some(values)
    }

    fn first(&self, window: Window, property: Atom, kind: AtomEnum) -> Option<u32> {
        self.values(window, property, kind)?.first().copied()
    }

    /// The window, if it is on show. One that closed meanwhile is not.
    fn shown(&self, window: Window, current: Option<u32>) -> Option<Shown> {
        // A window without the property has an empty one.
        let state = self
            .values(window, self.state, AtomEnum::ATOM)
            .unwrap_or_default();
        let furniture = self
            .values(window, self.kind, AtomEnum::ATOM)
            .is_some_and(|kinds| kinds.iter().any(|k| self.furniture.contains(k)));
        let on = self.first(window, self.desktop, AtomEnum::CARDINAL);
        if !on_show(state.contains(&self.minimised), furniture, on, current) {
            return None;
        }
        let size = self.x.get_geometry(window).ok()?.reply().ok()?;
        let at = self
            .x
            .translate_coordinates(window, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        Some(Shown {
            at: Rect {
                x: at.dst_x.into(),
                y: at.dst_y.into(),
                width: size.width.into(),
                height: size.height.into(),
            },
            fullscreen: state.contains(&self.fullscreen),
        })
    }

    /// The windows on show, front first. `all` is false under Wayland, where
    /// the X server does not know what lies in front of its windows: then only
    /// the one with the focus counts.
    fn windows(&self, all: bool) -> Vec<Shown> {
        let mut listed = Vec::new();
        if all {
            // Listed back to front.
            listed = self
                .values(self.root, self.stacking, AtomEnum::WINDOW)
                .unwrap_or_default();
            listed.reverse();
        }
        if listed.is_empty() {
            listed.extend(
                self.first(self.root, self.active, AtomEnum::WINDOW)
                    .filter(|&window| window != x11rb::NONE),
            );
        }
        let current = self.first(self.root, self.current_desktop, AtomEnum::CARDINAL);
        listed
            .into_iter()
            .filter_map(|window| self.shown(window, current))
            .collect()
    }
}

pub struct Front(Option<Server>);

impl Front {
    pub fn new() -> Self {
        Self(None)
    }

    /// Connected on first use, and again after the connection broke.
    fn server(&mut self) -> Option<&Server> {
        if self
            .0
            .as_ref()
            .map_or(true, |server| server.x.poll_for_event().is_err())
        {
            self.0 = Server::connect();
        }
        self.0.as_ref()
    }

    /// The windows on show, front first.
    pub fn windows(&mut self) -> Vec<Shown> {
        let all = std::env::var_os("WAYLAND_DISPLAY").is_none();
        self.server()
            .map(|server| server.windows(all))
            .unwrap_or_default()
    }

    /// Whether see-through windows are blended; without it they show black.
    /// Wayland always blends.
    pub fn composited(&mut self) -> bool {
        if wayland(
            std::env::var_os("WAYLAND_DISPLAY").is_some(),
            std::env::var("GDK_BACKEND").ok().as_deref(),
        ) {
            return true;
        }
        self.server().is_some_and(|server| {
            server
                .x
                .get_selection_owner(server.compositor)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|reply| reply.owner != x11rb::NONE)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wayland_session_is_wayland_unless_gtk_is_told_to_use_x() {
        assert!(wayland(true, None));
        assert!(wayland(true, Some("wayland")));
        assert!(!wayland(true, Some("x11")));
        assert!(!wayland(false, None));
    }

    #[test]
    fn minimised_windows_panels_and_other_workspaces_are_left_out() {
        assert!(on_show(false, false, Some(1), Some(1)));
        assert!(on_show(false, false, Some(u32::MAX), Some(1)));
        // A window manager without workspaces.
        assert!(on_show(false, false, None, None));
        assert!(!on_show(true, false, Some(1), Some(1)));
        assert!(!on_show(false, true, Some(1), Some(1)));
        assert!(!on_show(false, false, Some(0), Some(1)));
    }
}
