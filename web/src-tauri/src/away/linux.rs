//! Linux has no one way to ask.
//!
//! Idle time: GNOME's idle monitor over D-Bus; else the Wayland idle protocol
//! (`ext-idle-notify`: KDE, Sway, Hyprland and others); else, on an X11
//! session, the X screen saver extension. Under Wayland the X one is not
//! asked: XWayland only sees input to X windows.
//!
//! Lock: logind's `LockedHint` and the desktop's screen saver over D-Bus. A
//! locker that tells neither (swaylock on its own) is not seen; its idle time
//! still is.

use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_registry::WlRegistry, wl_seat::WlSeat};
use wayland_client::{delegate_noop, Connection, Dispatch, Proxy as _, QueueHandle};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1::{self, ExtIdleNotificationV1},
    ext_idle_notifier_v1::ExtIdleNotifierV1,
};
use x11rb::connection::Connection as _;
use x11rb::protocol::screensaver::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use zbus::blocking::{connection, Connection as Bus};
use zbus::message::Message;
use zbus::zvariant::OwnedValue;

use super::Sample;

/// A desktop service that does not answer must not stall the watch.
const BUS_TIMEOUT: Duration = Duration::from_secs(2);

/// The screen savers that say whether they are showing: name and object.
const SCREEN_SAVERS: [(&str, &str); 5] = [
    (
        "org.freedesktop.ScreenSaver",
        "/org/freedesktop/ScreenSaver",
    ),
    ("org.gnome.ScreenSaver", "/org/gnome/ScreenSaver"),
    ("org.cinnamon.ScreenSaver", "/org/cinnamon/ScreenSaver"),
    ("org.mate.ScreenSaver", "/org/mate/ScreenSaver"),
    ("org.xfce.ScreenSaver", "/org/xfce/ScreenSaver"),
];

pub struct Source {
    idle_after: Duration,
    idle: Option<Idle>,
    session: Option<Bus>,
    system: Option<Bus>,
}

impl Source {
    pub fn new(idle_after: Duration) -> Self {
        Self {
            idle_after,
            idle: None,
            session: None,
            system: None,
        }
    }

    pub fn sample(&mut self) -> Sample {
        if self.session.is_none() {
            self.session = bus(connection::Builder::session());
        }
        if self.system.is_none() {
            self.system = bus(connection::Builder::system());
        }
        // A source that stops answering is looked for again next time: the
        // app can start before the desktop is up, and a compositor restarts.
        let mut idle = self
            .idle
            .as_mut()
            .and_then(|source| source.read(self.session.as_ref()));
        if idle.is_none() {
            self.idle = Idle::find(self.session.as_ref(), self.idle_after);
            idle = self
                .idle
                .as_mut()
                .and_then(|source| source.read(self.session.as_ref()));
        }
        Sample {
            idle,
            locked: self.locked(),
        }
    }

    /// `None` where nothing here would ever say "locked".
    fn locked(&mut self) -> Option<bool> {
        let logind = self.system.as_ref().is_some_and(|bus| {
            let property = |name: &str| -> Option<bool> {
                let reply = bus
                    .call_method(
                        Some("org.freedesktop.login1"),
                        "/org/freedesktop/login1/session/auto",
                        Some("org.freedesktop.DBus.Properties"),
                        "Get",
                        &("org.freedesktop.login1.Session", name),
                    )
                    .ok()?;
                bool::try_from(reply.body().deserialize::<OwnedValue>().ok()?).ok()
            };
            // An inactive session is one another user has switched away from.
            property("LockedHint") == Some(true) || property("Active") == Some(false)
        });
        let savers: Vec<bool> = SCREEN_SAVERS
            .iter()
            .filter_map(|(name, path)| {
                let reply = ask(self.session.as_ref()?, name, path, "GetActive")?;
                reply.body().deserialize::<bool>().ok()
            })
            .collect();
        if logind || savers.contains(&true) {
            return Some(true);
        }
        // logind says "not locked" whether or not any locker ever tells it, so
        // only a screen saver that answers shows that a lock would be seen.
        (!savers.is_empty()).then_some(false)
    }
}

fn bus(builder: zbus::Result<connection::Builder<'_>>) -> Option<Bus> {
    builder.ok()?.method_timeout(BUS_TIMEOUT).build().ok()
}

/// Calls a service's method, but only while the service runs: a call to one
/// that does not would start it, and a second screen locker with it.
fn ask(bus: &Bus, service: &str, path: &str, method: &str) -> Option<Message> {
    let owned = bus
        .call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &service,
        )
        .ok()?;
    if !owned.body().deserialize::<bool>().ok()? {
        return None;
    }
    // Each of these services names its interface after itself.
    bus.call_method(Some(service), path, Some(service), method, &())
        .ok()
}

enum Idle {
    Gnome,
    Wayland(Wayland),
    X11(Box<(RustConnection, u32)>),
}

impl Idle {
    fn find(session: Option<&Bus>, idle_after: Duration) -> Option<Self> {
        if gnome_idle(session).is_some() {
            return Some(Self::Gnome);
        }
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            return Wayland::connect(idle_after).map(Self::Wayland);
        }
        let (x, screen) = x11rb::connect(None).ok()?;
        let root = x.setup().roots.get(screen)?.root;
        Some(Self::X11(Box::new((x, root))))
    }

    fn read(&mut self, session: Option<&Bus>) -> Option<Duration> {
        match self {
            Self::Gnome => gnome_idle(session),
            Self::Wayland(wayland) => wayland.idle(),
            Self::X11(x) => {
                let (x, root) = &**x;
                let info = x.screensaver_query_info(*root).ok()?.reply().ok()?;
                Some(Duration::from_millis(info.ms_since_user_input.into()))
            }
        }
    }
}

fn gnome_idle(session: Option<&Bus>) -> Option<Duration> {
    let reply = ask(
        session?,
        "org.gnome.Mutter.IdleMonitor",
        "/org/gnome/Mutter/IdleMonitor/Core",
        "GetIdletime",
    )?;
    reply
        .body()
        .deserialize::<u64>()
        .ok()
        .map(Duration::from_millis)
}

/// What the compositor's events have said so far.
#[derive(Default)]
struct Told {
    /// When the compositor said the user went idle, while they are.
    idled_at: Option<Instant>,
    closed: bool,
}

/// The compositor says once that the user has been idle for `idle_after`, and
/// once that they are back; a thread listens.
struct Wayland {
    told: Arc<Mutex<Told>>,
    idle_after: Duration,
}

impl Wayland {
    fn connect(idle_after: Duration) -> Option<Self> {
        let connection = Connection::connect_to_env().ok()?;
        let (globals, mut queue) = registry_queue_init::<Listener>(&connection).ok()?;
        let handle = queue.handle();
        let seat: WlSeat = globals.bind(&handle, 1..=1, ()).ok()?;
        let notifier: ExtIdleNotifierV1 = globals.bind(&handle, 1..=2, ()).ok()?;
        let timeout = u32::try_from(idle_after.as_millis()).unwrap_or(u32::MAX);
        // Away is about input, as on the other systems: a playing video does not
        // keep the user here. Version 1 can only ask the other way.
        if notifier.version() >= 2 {
            notifier.get_input_idle_notification(timeout, &seat, &handle, ());
        } else {
            notifier.get_idle_notification(timeout, &seat, &handle, ());
        }
        connection.flush().ok()?;
        let told = Arc::new(Mutex::new(Told::default()));
        let mut listener = Listener(told.clone());
        thread::spawn(move || {
            while queue.blocking_dispatch(&mut listener).is_ok() {}
            listener
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .closed = true;
        });
        Some(Self { told, idle_after })
    }

    fn idle(&self) -> Option<Duration> {
        let told = self.told.lock().unwrap_or_else(PoisonError::into_inner);
        if told.closed {
            return None;
        }
        Some(
            told.idled_at
                .map_or(Duration::ZERO, |at| self.idle_after + at.elapsed()),
        )
    }
}

struct Listener(Arc<Mutex<Told>>);

impl Dispatch<ExtIdleNotificationV1, ()> for Listener {
    fn event(
        listener: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let mut told = listener.0.lock().unwrap_or_else(PoisonError::into_inner);
        match event {
            ext_idle_notification_v1::Event::Idled => told.idled_at = Some(Instant::now()),
            ext_idle_notification_v1::Event::Resumed => told.idled_at = None,
            _ => {}
        }
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for Listener {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Listener: ignore WlSeat);
delegate_noop!(Listener: ExtIdleNotifierV1);
