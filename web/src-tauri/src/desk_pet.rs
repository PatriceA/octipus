//! The desk pet: the companion in a small window of its own that stays on top,
//! for people who want it on screen while they work. Off unless switched on in
//! the tray menu or under *Presence & notifications*.
//!
//! The window is the `/desk-pet` page of the web app (`web/components/desk-pet`).
//! That page has no connection of its own: the main window says how the
//! companion looks (`desk_pet_update`) and what waits for the user
//! (`companion_requests`), and this side passes it on.
//!
//! The window exists only while the pet is on and no full-screen app is in
//! front on its display. One thread makes, moves and closes it: a window made
//! from a menu or command handler deadlocks on Windows.
//!
//! Each system lists the windows on screen in its own way and says which are
//! full-screen (`desk_pet/linux.rs`, `desk_pet/windows.rs`,
//! `desk_pet/macos.rs`).

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{
    AppHandle, Emitter as _, Manager as _, PhysicalPosition, State, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder,
};
use tauri_plugin_store::StoreExt as _;

use crate::companion::MAIN_WINDOW;
use crate::SETTINGS_STORE;

#[cfg(target_os = "linux")]
#[path = "desk_pet/linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "desk_pet/macos.rs"]
mod platform;
#[cfg(windows)]
#[path = "desk_pet/windows.rs"]
mod platform;
// Windows' own rules, built for tests everywhere.
#[cfg(any(windows, test))]
#[path = "desk_pet/windows_rules.rs"]
mod windows_rules;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod platform {
    pub const PLACES_WINDOWS: bool = false;
    pub struct Front;
    impl Front {
        pub fn new() -> Self {
            Self
        }
        pub fn windows(&mut self) -> Vec<super::Shown> {
            Vec::new()
        }
        pub fn composited(&mut self) -> bool {
            false
        }
    }
    pub fn limits() -> super::Limits {
        super::Limits {
            placed: false,
            sees_fullscreen: false,
        }
    }
}

pub const LABEL: &str = "desk-pet";
/// The window's side, in logical pixels. Clicks outside it are not its own.
const SIDE: f64 = 96.0;
/// Kept free between the pet and the edge of the screen, in logical pixels.
const MARGIN: f64 = 12.0;
const ON_KEY: &str = "deskPet";
const HOME_KEY: &str = "deskPetPosition";
/// How often the front window is looked at while the pet is on. Nothing runs
/// while it is off.
const LOOK_EVERY: Duration = Duration::from_secs(2);
const VIEW_EVENT: &str = "desk-pet:view";
/// Tells the main window's settings that the tray switched the pet.
const CHANGED_EVENT: &str = "desk-pet:changed";
/// macOS gives window places in points; the others in physical pixels.
const IN_POINTS: bool = cfg!(target_os = "macos");
const MAX_LOOK_BYTES: usize = 4 * 1024;
/// A drag that has not moved the window for this long is over.
const DRAG_IDLE: Duration = Duration::from_secs(10);
/// A dragged place is kept once it has held this long, by when a change of the
/// displays that moved the window has been heard of.
const SETTLE: Duration = Duration::from_secs(1);
/// From this percentage of a display's free area, a window in front hides what
/// is behind it: half, less what frames and gaps take from a half-tiled one.
const LARGE_PERCENT: i64 = 45;

/// A rectangle on the desktop, in the units the system places windows in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    fn contains(self, (x, y): (i32, i32)) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }

    fn centre(self) -> (i32, i32) {
        (self.x + self.width / 2, self.y + self.height / 2)
    }

    fn area(self) -> i64 {
        i64::from(self.width) * i64::from(self.height)
    }
}

/// A program's window on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shown {
    pub at: Rect,
    /// Full-screen, as its system tells it.
    pub fullscreen: bool,
}

/// A display, as far as the pet cares.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Screen {
    /// The whole display.
    full: Rect,
    /// What panels and docks leave free.
    work: Rect,
    /// The pet's side and margin on this display.
    side: i32,
    margin: i32,
}

impl Screen {
    /// The nearest place to `from` that keeps the whole pet in the free area.
    fn keep_in(&self, (x, y): (i32, i32)) -> (i32, i32) {
        let along =
            |at: i32, start: i32, length: i32| at.min(start + length - self.side).max(start);
        (
            along(x, self.work.x, self.work.width),
            along(y, self.work.y, self.work.height),
        )
    }

    /// Where a pet that never was dragged sits: bottom right.
    fn first_place(&self) -> (i32, i32) {
        self.keep_in((
            self.work.x + self.work.width - self.side - self.margin,
            self.work.y + self.work.height - self.side - self.margin,
        ))
    }

    /// The corner nearest to `from`, where the pet sleeps.
    fn corner(&self, from: (i32, i32)) -> (i32, i32) {
        let (cx, cy) = (from.0 + self.side / 2, from.1 + self.side / 2);
        let (mx, my) = self.work.centre();
        let x = if cx < mx {
            self.work.x + self.margin
        } else {
            self.work.x + self.work.width - self.side - self.margin
        };
        let y = if cy < my {
            self.work.y + self.margin
        } else {
            self.work.y + self.work.height - self.side - self.margin
        };
        self.keep_in((x, y))
    }

    /// How far `point` is from this display, squared.
    fn distance(&self, (x, y): (i32, i32)) -> i64 {
        let gap = |at: i32, start: i32, length: i32| {
            i64::from((start - at).max(at - (start + length)).max(0))
        };
        gap(x, self.full.x, self.full.width).pow(2) + gap(y, self.full.y, self.full.height).pow(2)
    }
}

/// The pet's display and its place there while awake. `screens` has the primary
/// display first. A remembered place on a display that is gone moves to the
/// nearest one that is left.
fn settle(screens: &[Screen], home: Option<(i32, i32)>) -> Option<(Screen, (i32, i32))> {
    let first = *screens.first()?;
    let Some(home) = home else {
        return Some((first, first.first_place()));
    };
    let screen = screens
        .iter()
        .copied()
        .min_by_key(|s| s.distance((home.0 + s.side / 2, home.1 + s.side / 2)))?;
    Some((screen, screen.keep_in(home)))
}

/// Whether a full-screen app is in front on the pet's display, wherever the
/// focus is. `windows` has the front one first. Looking down the display's own
/// windows, a small one (a dialog, a palette) does not end the search; one
/// about half the space panels leave free, or larger, does.
fn covered(windows: &[Shown], screen: &Screen) -> bool {
    for window in windows {
        if !screen.full.contains(window.at.centre()) {
            continue;
        }
        if window.fullscreen {
            return true;
        }
        if window.at.area() * 100 >= screen.work.area() * LARGE_PERCENT {
            return false;
        }
    }
    false
}

/// How the companion looks, from the main window.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Look {
    /// The companion's presence: `idle`, `working`, `sleeping`…
    pub state: String,
    /// The saved appearance, passed through to the avatar.
    pub appearance: Option<serde_json::Value>,
    /// The character chosen for this computer.
    pub character: String,
    /// Whether animation is switched on.
    pub motion: bool,
}

impl Default for Look {
    fn default() -> Self {
        Self {
            state: "idle".into(),
            appearance: None,
            character: "account".into(),
            motion: true,
        }
    }
}

/// What the pet's page draws.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct View {
    #[serde(flatten)]
    look: Look,
    /// Things waiting for the user: the badge.
    waiting: usize,
    /// Asleep in a corner.
    asleep: bool,
    /// The window is not see-through here, so the page fills it.
    solid: bool,
}

/// Something waiting wakes a pet that rests. It sleeps once the companion does:
/// after twenty quiet minutes. Nothing moves while the user is away.
fn view(look: &Look, waiting: usize, away: bool, solid: bool) -> View {
    let mut look = look.clone();
    if waiting > 0 && matches!(look.state.as_str(), "idle" | "sleeping" | "done") {
        look.state = "waiting".into();
    }
    look.motion &= !away;
    let asleep = look.state == "sleeping";
    View {
        look,
        waiting,
        asleep,
        solid,
    }
}

#[derive(Default)]
struct Inner {
    on: bool,
    /// The app is quitting with its main window.
    closing: bool,
    look: Look,
    waiting: usize,
    /// The first thing waiting, which a click opens.
    first: Option<String>,
    /// Where the user left the pet.
    home: Option<(i32, i32)>,
    /// When the user's drag began or last moved the window. A move outside one
    /// is the system's (or this module's) and is not remembered.
    drag: Option<Instant>,
    /// Where the drag has the window and since when, until it is known that the
    /// system did not move it there.
    moved_to: Option<((i32, i32), Instant)>,
    view: Option<View>,
}

impl Inner {
    /// The window moved. Whether it may be the user's doing.
    fn note_move(&mut self, to: (i32, i32), now: Instant) -> bool {
        let dragging = self.dragging(now);
        self.drag = dragging.then_some(now);
        if dragging {
            self.moved_to = Some((to, now));
        }
        dragging
    }

    /// Take the dragged place as home once it has held, and give it to be
    /// stored. Not when the displays are no longer those the pet was placed
    /// for: then the system moved it, as when a display is unplugged.
    fn keep_move(
        &mut self,
        placed_for: Option<&[Screen]>,
        displays: &[Screen],
        now: Instant,
    ) -> Option<(i32, i32)> {
        let (to, since) = self.moved_to?;
        if placed_for != Some(displays) {
            self.end_drag();
            return None;
        }
        if now.saturating_duration_since(since) < SETTLE {
            return None;
        }
        self.moved_to = None;
        self.home = Some(to);
        Some(to)
    }

    /// A drag has the window, or had it a moment ago.
    fn dragging(&self, now: Instant) -> bool {
        self.drag
            .is_some_and(|last| now.saturating_duration_since(last) <= DRAG_IDLE)
    }

    /// Where to move the window to, if at all, `placed` being what it was last
    /// placed for: when it is new, when the displays change, and when it falls
    /// asleep or wakes. Sleeping and waking wait until a drag is over, so that
    /// the drop is not lost.
    fn target(
        &self,
        placed: Option<&(bool, Vec<Screen>)>,
        asleep: bool,
        screens: &[Screen],
        now: Instant,
    ) -> Option<(i32, i32)> {
        let moves = placed.map_or(true, |(was_asleep, placed_for)| {
            placed_for.as_slice() != screens || (*was_asleep != asleep && !self.dragging(now))
        });
        if !moves {
            return None;
        }
        let (screen, home) = settle(screens, self.home)?;
        Some(if asleep { screen.corner(home) } else { home })
    }

    /// The window is about to be moved or closed from here.
    fn end_drag(&mut self) {
        self.drag = None;
        self.moved_to = None;
    }
}

pub struct Pet {
    inner: Mutex<Inner>,
    wake: Sender<()>,
}

fn inner(pet: &Pet) -> MutexGuard<'_, Inner> {
    pet.inner.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wake(pet: &Pet) {
    if pet.wake.send(()).is_err() {
        log::warn!("the desk pet is not being looked after; restart the app");
    }
}

fn stored(app: &AppHandle) -> (bool, Option<(i32, i32)>) {
    match app.store(SETTINGS_STORE) {
        Ok(store) => (
            store.get(ON_KEY).and_then(|v| v.as_bool()).unwrap_or(false),
            store
                .get(HOME_KEY)
                .and_then(|v| serde_json::from_value(v).ok()),
        ),
        Err(e) => {
            log::warn!("settings store unreadable, the desk pet stays off: {e}");
            (false, None)
        }
    }
}

/// Whether the pet is switched on. For the tray's tick.
pub fn is_on(app: &AppHandle) -> bool {
    stored(app).0
}

/// Start looking after the window.
pub fn setup(app: &AppHandle) {
    let (on, home) = stored(app);
    let (sender, receiver) = mpsc::channel();
    app.manage(Pet {
        inner: Mutex::new(Inner {
            on,
            home,
            ..Inner::default()
        }),
        wake: sender,
    });
    let app = app.clone();
    thread::spawn(move || {
        let mut keeper = Keeper::new();
        loop {
            keeper.look(&app);
            let (on, moving) = {
                let pet = app.state::<Pet>();
                let inner = inner(&pet);
                (inner.on, inner.moved_to.is_some())
            };
            let woken = if on {
                receiver.recv_timeout(if moving { SETTLE } else { LOOK_EVERY })
            } else {
                receiver.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            if woken == Err(RecvTimeoutError::Disconnected) {
                return;
            }
            // Several changes at once are one look.
            while receiver.try_recv().is_ok() {}
        }
    });
}

/// What the thread that looks after the window remembers.
struct Keeper {
    front: platform::Front,
    /// What the window was last placed for.
    placed: Option<(bool, Vec<Screen>)>,
    solid: bool,
}

impl Keeper {
    fn new() -> Self {
        Self {
            front: platform::Front::new(),
            placed: None,
            solid: false,
        }
    }

    /// Make, move, tell or close the window, as things stand.
    fn look(&mut self, app: &AppHandle) {
        let pet = app.state::<Pet>();
        let on = {
            let inner = inner(&pet);
            inner.on && !inner.closing
        };
        if !on {
            inner(&pet).end_drag();
            discard(app);
            return;
        }
        let screens = match screens(app) {
            Ok(screens) => screens,
            Err(e) => {
                log::warn!("could not read the displays for the desk pet: {e}");
                return;
            }
        };
        let (dragged_to, home) = {
            let mut inner = inner(&pet);
            let placed_for = self.placed.as_ref().map(|(_, screens)| screens.as_slice());
            let kept = inner.keep_move(placed_for, &screens, Instant::now());
            (kept, inner.home)
        };
        if let Some(to) = dragged_to {
            remember(app, to);
        }
        let Some((screen, _)) = settle(&screens, home) else {
            return;
        };
        if covered(&self.front.windows(), &screen) {
            inner(&pet).end_drag();
            discard(app);
            return;
        }
        let existing = app.get_webview_window(LABEL);
        if existing.is_none() {
            self.placed = None;
            self.solid = !self.front.composited() || cfg!(target_os = "macos");
        }
        let away = crate::away::is_away(app);
        let (now, news) = {
            let mut inner = inner(&pet);
            let now = view(&inner.look, inner.waiting, away, self.solid);
            let news = inner.view.as_ref() != Some(&now);
            inner.view = Some(now.clone());
            (now, news)
        };
        let window = match existing {
            Some(window) => window,
            None => match create(app, self.solid) {
                Ok(window) => window,
                Err(e) => {
                    log::warn!("could not open the desk pet: {e}");
                    return;
                }
            },
        };
        // Moved only when it falls asleep, wakes or the displays change, so
        // that it stays where the user drops it.
        let target = inner(&pet).target(self.placed.as_ref(), now.asleep, &screens, Instant::now());
        if let Some(target) = target {
            inner(&pet).end_drag();
            if let Err(e) = move_to(&window, target) {
                log::warn!("could not place the desk pet: {e}");
            }
            // On Windows it was made visible: showing it later would give it
            // the keyboard (see `create`).
            if self.placed.is_none() && !cfg!(windows) {
                if let Err(e) = window.show() {
                    log::warn!("could not show the desk pet: {e}");
                }
            }
            self.placed = Some((now.asleep, screens));
        }
        if news {
            if let Err(e) = app.emit_to(LABEL, VIEW_EVENT, now) {
                log::warn!("could not tell the desk pet how to look: {e}");
            }
        }
        // Quitting began while the window was being made.
        if inner(&pet).closing {
            discard(app);
        }
    }
}

fn screens(app: &AppHandle) -> tauri::Result<Vec<Screen>> {
    let primary = app.primary_monitor()?.map(|m| *m.position());
    let mut monitors = app.available_monitors()?;
    monitors.sort_by_key(|m| Some(*m.position()) != primary);
    Ok(monitors
        .iter()
        .map(|monitor| {
            let scale = monitor.scale_factor();
            let unit = if IN_POINTS { scale } else { 1.0 };
            let rect = |x: i32, y: i32, width: u32, height: u32| Rect {
                x: (f64::from(x) / unit).round() as i32,
                y: (f64::from(y) / unit).round() as i32,
                width: (f64::from(width) / unit).round() as i32,
                height: (f64::from(height) / unit).round() as i32,
            };
            let (at, size, work) = (monitor.position(), monitor.size(), monitor.work_area());
            Screen {
                full: rect(at.x, at.y, size.width, size.height),
                work: rect(
                    work.position.x,
                    work.position.y,
                    work.size.width,
                    work.size.height,
                ),
                side: (SIDE * scale / unit).round() as i32,
                margin: (MARGIN * scale / unit).round() as i32,
            }
        })
        .collect())
}

fn move_to(window: &WebviewWindow, (x, y): (i32, i32)) -> tauri::Result<()> {
    if IN_POINTS {
        window.set_position(tauri::LogicalPosition::new(f64::from(x), f64::from(y)))
    } else {
        window.set_position(PhysicalPosition::new(x, y))
    }
}

fn create(app: &AppHandle, solid: bool) -> tauri::Result<WebviewWindow> {
    let builder = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App("desk-pet".into()))
        .title("Octipus desk pet")
        .inner_size(SIDE, SIDE)
        .decorations(false)
        .shadow(false)
        .always_on_top(true)
        .visible_on_all_workspaces(true)
        .skip_taskbar(true)
        .maximizable(false)
        .minimizable(false)
        // Windows shows a window without giving it the keyboard only while it
        // is being made; the other systems place it first.
        .visible(cfg!(windows))
        .focused(false)
        .focusable(false)
        // On a Mac the first click on an inactive window is otherwise eaten.
        .accept_first_mouse(true)
        // Without its own smallest size Windows makes a window some 136 wide.
        .min_inner_size(SIDE, SIDE)
        .max_inner_size(SIDE, SIDE)
        // Not on Linux either: see `platform::hold_size`.
        .resizable(false);
    // A see-through window on a Mac needs a private API, which the app does
    // not use.
    #[cfg(not(target_os = "macos"))]
    let builder = builder.transparent(!solid);
    #[cfg(target_os = "macos")]
    let _ = solid;
    let window = builder.build()?;
    #[cfg(target_os = "linux")]
    {
        let pet = window.clone();
        window.run_on_main_thread(move || {
            if let Err(e) = platform::hold_size(&pet, SIDE as i32) {
                log::warn!("could not size the desk pet: {e}");
            }
        })?;
    }
    #[cfg(windows)]
    {
        // The system's smallest size applied while it was made.
        window.set_size(tauri::LogicalSize::new(SIDE, SIDE))?;
        platform::keep_out_of_switchers(&window)?;
    }
    Ok(window)
}

/// Close the pet's window, if there is one.
fn discard(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(LABEL) {
        if let Err(e) = window.destroy() {
            log::warn!("could not close the desk pet: {e}");
        }
    }
}

/// The main window is closing for good: a pet left open would keep the app
/// running.
pub fn quit(app: &AppHandle) {
    inner(&app.state::<Pet>()).closing = true;
    discard(app);
}

/// Switch the pet on or off, from the tray or the settings.
pub fn set_on(app: &AppHandle, on: bool) -> Result<(), String> {
    let store = app
        .store(SETTINGS_STORE)
        .map_err(|e| format!("could not open the settings: {e}"))?;
    store.set(ON_KEY, on);
    store
        .save()
        .map_err(|e| format!("could not save the desk pet setting: {e}"))?;
    let pet = app.state::<Pet>();
    inner(&pet).on = on;
    wake(&pet);
    crate::companion::tick_desk_pet(app, on);
    if let Err(e) = app.emit_to(MAIN_WINDOW, CHANGED_EVENT, on) {
        log::warn!("could not tell the settings about the desk pet: {e}");
    }
    Ok(())
}

/// What is waiting for the user changed.
pub fn waiting(app: &AppHandle, total: usize, first: Option<String>) {
    let pet = app.state::<Pet>();
    {
        let mut inner = inner(&pet);
        inner.waiting = total;
        inner.first = first;
    }
    wake(&pet);
}

/// The window moved. Only a move by the user's drag is remembered.
pub fn moved(window: &tauri::Window, to: PhysicalPosition<i32>) {
    let app = window.app_handle();
    let unit = if IN_POINTS {
        window.scale_factor().unwrap_or_else(|e| {
            log::warn!("could not read the desk pet's scale: {e}");
            1.0
        })
    } else {
        1.0
    };
    let to = (
        (f64::from(to.x) / unit).round() as i32,
        (f64::from(to.y) / unit).round() as i32,
    );
    let pet = app.state::<Pet>();
    if inner(&pet).note_move(to, Instant::now()) {
        wake(&pet);
    }
}

/// Keep the pet's place over a restart. The store writes to disk on its own,
/// shortly after the last change.
fn remember(app: &AppHandle, to: (i32, i32)) {
    match app.store(SETTINGS_STORE) {
        Ok(store) => store.set(HOME_KEY, serde_json::json!(to)),
        Err(e) => log::warn!("could not remember where the desk pet is: {e}"),
    }
}

/// How the companion looks now, from the main window.
#[tauri::command]
pub fn desk_pet_update(pet: State<'_, Pet>, look: Look) -> Result<(), String> {
    let size = serde_json::to_vec(&look).map_err(|e| e.to_string())?.len();
    if size > MAX_LOOK_BYTES {
        return Err(format!("the look is over {MAX_LOOK_BYTES} bytes"));
    }
    inner(&pet).look = look;
    wake(&pet);
    Ok(())
}

/// What the pet's page draws, for when it has just loaded.
#[tauri::command]
pub fn desk_pet_view(pet: State<'_, Pet>) -> Option<View> {
    inner(&pet).view.clone()
}

/// What this computer can do, so that the settings promise no more.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    /// The pet can stay on top, go to a corner and remember its place.
    pub placed: bool,
    /// It can tell that another app is full-screen.
    pub sees_fullscreen: bool,
}

#[derive(Serialize)]
pub struct Status {
    on: bool,
    #[serde(flatten)]
    limits: Limits,
}

#[tauri::command]
pub fn desk_pet_status(pet: State<'_, Pet>) -> Status {
    Status {
        on: inner(&pet).on,
        limits: platform::limits(),
    }
}

#[tauri::command]
pub fn desk_pet_set(app: AppHandle, on: bool) -> Result<(), String> {
    set_on(&app, on)
}

/// A click on the pet: on to what waits for the user, else to the app.
#[tauri::command]
pub fn desk_pet_open(app: AppHandle, pet: State<'_, Pet>) {
    let first = inner(&pet).first.clone();
    match first {
        Some(id) => crate::companion::answer(&app, "open", &id),
        None => crate::companion::show_main(&app),
    }
}

/// The pointer went down on the pet and moved: hand the window to the system.
#[tauri::command]
pub fn desk_pet_drag(window: WebviewWindow, pet: State<'_, Pet>) -> Result<(), String> {
    if window.label() != LABEL {
        return Err("only the desk pet is dragged this way".into());
    }
    inner(&pet).drag = Some(Instant::now());
    window
        .start_dragging()
        .map_err(|e| format!("could not drag the desk pet: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn rect(x: i32, y: i32, width: i32, height: i32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    /// A display with a 40 high panel at the bottom.
    fn screen(x: i32) -> Screen {
        Screen {
            full: rect(x, 0, 1920, 1080),
            work: rect(x, 0, 1920, 1040),
            side: 96,
            margin: 12,
        }
    }

    fn look(state: &str) -> Look {
        Look {
            state: state.into(),
            ..Look::default()
        }
    }

    #[test]
    fn a_new_pet_sits_bottom_right_of_the_primary_display() {
        let (on, at) = settle(&[screen(0), screen(1920)], None).expect("a display");
        assert_eq!(on, screen(0));
        assert_eq!(at, (1812, 932));
        assert_eq!(settle(&[], None), None);
    }

    #[test]
    fn a_dragged_pet_stays_on_its_display_and_inside_the_free_area() {
        let screens = [screen(0), screen(1920)];
        let at = |home| settle(&screens, Some(home)).expect("a display");
        assert_eq!(at((2500, 300)), (screen(1920), (2500, 300)));
        // Under the panel, and past the edge.
        assert_eq!(at((500, 1050)).1, (500, 944));
        assert_eq!(at((-40, -10)).1, (0, 0));
    }

    #[test]
    fn a_pet_whose_display_is_gone_comes_to_the_nearest_one() {
        let (on, at) = settle(&[screen(0)], Some((3000, 500))).expect("a display");
        assert_eq!(on, screen(0));
        assert_eq!(at, (1824, 500));
    }

    #[test]
    fn it_sleeps_in_the_nearest_corner() {
        let screen = screen(0);
        assert_eq!(screen.corner((100, 100)), (12, 12));
        assert_eq!(screen.corner((1500, 100)), (1812, 12));
        assert_eq!(screen.corner((100, 800)), (12, 932));
        assert_eq!(screen.corner((1500, 800)), (1812, 932));
    }

    fn window(x: i32, width: i32, height: i32) -> Shown {
        Shown {
            at: rect(x, 0, width, height),
            fullscreen: false,
        }
    }

    fn full_screen(x: i32) -> Shown {
        Shown {
            fullscreen: true,
            ..window(x, 1920, 1080)
        }
    }

    #[test]
    fn a_full_screen_app_hides_it_on_that_display_only() {
        let game = [full_screen(0)];
        assert!(covered(&game, &screen(0)));
        assert!(!covered(&game, &screen(1920)));
        assert!(!covered(&[], &screen(0)));
    }

    #[test]
    fn a_full_screen_app_counts_while_the_focus_is_on_another_display() {
        // Front first: an editor on the second display, the film on the first.
        let windows = [window(1920, 1920, 1040), full_screen(0)];
        assert!(covered(&windows, &screen(0)));
        assert!(!covered(&windows, &screen(1920)));
    }

    #[test]
    fn only_a_large_window_in_front_uncovers_it() {
        assert!(covered(
            &[window(100, 600, 400), full_screen(0)],
            &screen(0)
        ));
        assert!(!covered(
            &[window(0, 1920, 1040), full_screen(0)],
            &screen(0)
        ));
        // Half-tiled windows end above the panel, and frames and gaps take
        // some more: neither is half of the display, and together they hide
        // what is behind them.
        for (width, height) in [(960, 1040), (940, 1010)] {
            let tiled = [
                window(0, width, height),
                window(960, width, height),
                full_screen(0),
            ];
            assert!(!covered(&tiled, &screen(0)), "{width}x{height}");
        }
    }

    #[test]
    fn a_pet_woken_while_it_is_dragged_stays_where_it_is_dropped() {
        let screens = vec![screen(0)];
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let asleep = (true, screens.clone());
        let mut pet = Inner {
            home: Some((500, 500)),
            ..Inner::default()
        };
        // Asleep in its corner, the pet is dragged, and something waits
        // before the drop has held.
        pet.drag = Some(at(0));
        assert!(pet.note_move((100, 200), at(500)));
        assert_eq!(pet.target(Some(&asleep), false, &screens, at(600)), None);
        assert_eq!(
            pet.keep_move(Some(&screens), &screens, at(1_600)),
            Some((100, 200))
        );
        assert_eq!(pet.target(Some(&asleep), false, &screens, at(1_700)), None);
        // The same drag goes on.
        assert!(pet.note_move((300, 400), at(5_000)));
        assert_eq!(
            pet.keep_move(Some(&screens), &screens, at(6_100)),
            Some((300, 400))
        );
        // It is over: now the window is moved, to where it was dropped.
        assert_eq!(
            pet.target(Some(&asleep), false, &screens, at(16_000)),
            Some((300, 400))
        );
        // Without a drag, sleeping and waking move it at once; changed
        // displays do even during one.
        let awake = (false, screens.clone());
        assert_eq!(
            pet.target(Some(&awake), true, &screens, at(16_000)),
            Some((12, 12))
        );
        pet.drag = Some(at(20_000));
        assert!(pet
            .target(Some(&awake), false, &[screen(1920)], at(20_100))
            .is_some());
        assert_eq!(pet.target(Some(&awake), false, &screens, at(20_100)), None);
        assert_eq!(
            pet.target(None, false, &screens, at(20_100)),
            Some((300, 400))
        );
    }

    #[test]
    fn a_drag_is_remembered_and_a_move_by_the_system_is_not() {
        let screens = [screen(0), screen(1920)];
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let placed = Some(&screens[..]);
        let mut pet = Inner::default();
        // No drag: nothing to keep.
        assert!(!pet.note_move((1, 1), at(0)));
        assert_eq!(pet.keep_move(placed, &screens, at(5_000)), None);

        pet.drag = Some(at(0));
        assert!(pet.note_move((100, 200), at(1_000)));
        // Not until it has held.
        assert_eq!(pet.keep_move(placed, &screens, at(1_500)), None);
        assert_eq!(pet.keep_move(placed, &screens, at(2_000)), Some((100, 200)));
        // Later moves of the same drag, past the idle time from its start.
        assert!(pet.note_move((110, 200), at(9_000)));
        assert!(pet.note_move((120, 200), at(18_000)));
        assert_eq!(
            pet.keep_move(placed, &screens, at(19_000)),
            Some((120, 200))
        );

        // A display is unplugged, and the system moves the window before that
        // is heard of.
        assert!(pet.note_move((900, 900), at(20_000)));
        assert_eq!(pet.keep_move(placed, &screens, at(20_100)), None);
        assert_eq!(pet.keep_move(placed, &screens[..1], at(21_100)), None);
        assert!(!pet.note_move((901, 900), at(21_200)));
        assert_eq!(pet.home, Some((120, 200)));

        // Long after a drag went quiet.
        pet.drag = Some(at(30_000));
        assert!(!pet.note_move((5, 5), at(41_000)));
        assert_eq!(pet.home, Some((120, 200)));
    }

    #[test]
    fn something_waiting_wakes_it_and_shows_on_the_badge() {
        let resting = view(&look("sleeping"), 2, false, false);
        assert_eq!(
            (resting.look.state.as_str(), resting.waiting, resting.asleep),
            ("waiting", 2, false)
        );
        // Busy stays busy, with the badge.
        let busy = view(&look("working"), 1, false, false);
        assert_eq!((busy.look.state.as_str(), busy.waiting), ("working", 1));
    }

    #[test]
    fn it_sleeps_when_the_companion_does() {
        assert!(view(&look("sleeping"), 0, false, false).asleep);
        assert!(!view(&look("idle"), 0, false, false).asleep);
        assert!(!view(&look("working"), 0, false, false).asleep);
    }

    #[test]
    fn nothing_moves_while_the_user_is_away() {
        assert!(view(&look("working"), 0, false, false).look.motion);
        assert!(!view(&look("working"), 0, true, false).look.motion);
    }

    #[test]
    fn the_page_reads_one_flat_object() {
        let shown = serde_json::to_value(view(&Look::default(), 0, false, true)).expect("JSON");
        assert_eq!(
            shown,
            serde_json::json!({
                "state": "idle", "appearance": null, "character": "account",
                "motion": true, "waiting": 0, "asleep": false, "solid": true,
            })
        );
    }

    /// The system's calls answer without failing; what they say depends on
    /// the machine.
    #[test]
    fn this_system_can_be_asked_about_its_front_window() {
        let mut front = platform::Front::new();
        println!(
            "windows: {:?}, composited: {}, {:?}",
            front.windows(),
            front.composited(),
            platform::limits()
        );
    }
}
