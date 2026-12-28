//! Linux: which window is full-screen, asked of the X server.
//!
//! Under Wayland no program may ask about another's windows, or put its own on
//! top or at a chosen place. There only full-screen X programs (XWayland, many
//! games) are seen.

use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt as _, Window};
use x11rb::rust_connection::RustConnection;

use super::{Limits, Rect};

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
    state: Atom,
    fullscreen: Atom,
    /// The selection a compositing manager of this screen holds.
    compositor: Atom,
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
        let state = atom("_NET_WM_STATE")?;
        let fullscreen = atom("_NET_WM_STATE_FULLSCREEN")?;
        let compositor = atom(&format!("_NET_WM_CM_S{screen}"))?;
        Some(Self {
            x,
            root,
            active,
            state,
            fullscreen,
            compositor,
        })
    }

    fn values(&self, window: Window, property: Atom, kind: AtomEnum) -> Option<Vec<u32>> {
        let reply = self
            .x
            .get_property(false, window, property, kind, 0, 64)
            .ok()?
            .reply()
            .ok()?;
        let values = reply.value32()?.collect();
        Some(values)
    }

    /// The front window's place, if it is full-screen.
    fn front_fullscreen(&self) -> Option<Rect> {
        let window = *self
            .values(self.root, self.active, AtomEnum::WINDOW)?
            .first()?;
        if window == x11rb::NONE
            || !self
                .values(window, self.state, AtomEnum::ATOM)?
                .contains(&self.fullscreen)
        {
            return None;
        }
        let size = self.x.get_geometry(window).ok()?.reply().ok()?;
        let at = self
            .x
            .translate_coordinates(window, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        Some(Rect {
            x: at.dst_x.into(),
            y: at.dst_y.into(),
            width: size.width.into(),
            height: size.height.into(),
        })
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

    pub fn fullscreen(&mut self) -> Option<Rect> {
        self.server()?.front_fullscreen()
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
}
