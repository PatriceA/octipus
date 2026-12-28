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
//! front of it. One thread makes, moves and closes it: a window made from a
//! menu or command handler deadlocks on Windows.
//!
//! Each system says in its own way which window is full-screen
//! (`desk_pet/linux.rs`, `desk_pet/windows.rs`, `desk_pet/macos.rs`).

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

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
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod platform {
    pub const PLACES_WINDOWS: bool = false;
    pub struct Front;
    impl Front {
        pub fn new() -> Self {
            Self
        }
        pub fn fullscreen(&mut self) -> Option<super::Rect> {
            None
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

/// Whether the full-screen window in front is on the pet's display.
fn covered(fullscreen: Option<Rect>, screen: &Screen) -> bool {
    fullscreen.is_some_and(|window| screen.full.contains(window.centre()))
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
    /// The window is being moved by the user, not by this module.
    dragged: bool,
    view: Option<View>,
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
            let on = inner(&app.state::<Pet>()).on;
            let woken = if on {
                receiver.recv_timeout(LOOK_EVERY)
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
        let (on, home) = {
            let inner = inner(&pet);
            (inner.on && !inner.closing, inner.home)
        };
        if !on {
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
        let Some((screen, home)) = settle(&screens, home) else {
            return;
        };
        if covered(self.front.fullscreen(), &screen) {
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
        let place = (now.asleep, screens);
        if self.placed.as_ref() != Some(&place) {
            let target = if now.asleep {
                screen.corner(home)
            } else {
                home
            };
            inner(&pet).dragged = false;
            if let Err(e) = move_to(&window, target) {
                log::warn!("could not place the desk pet: {e}");
            }
            if self.placed.is_none() {
                if let Err(e) = window.show() {
                    log::warn!("could not show the desk pet: {e}");
                }
            }
            self.placed = Some(place);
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
        .visible(false)
        .focused(false)
        .focusable(false)
        // On a Mac the first click on an inactive window is otherwise eaten.
        .accept_first_mouse(true);
    // GTK makes a window that cannot be resized at least 200 high; equal
    // smallest and largest sizes hold it at the pet's size instead.
    #[cfg(target_os = "linux")]
    let builder = builder
        .resizable(true)
        .min_inner_size(SIDE, SIDE)
        .max_inner_size(SIDE, SIDE);
    #[cfg(not(target_os = "linux"))]
    let builder = builder.resizable(false);
    // A see-through window on a Mac needs a private API, which the app does
    // not use.
    #[cfg(not(target_os = "macos"))]
    let builder = builder.transparent(!solid);
    #[cfg(target_os = "macos")]
    let _ = solid;
    builder.build()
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
    {
        let pet = app.state::<Pet>();
        let mut inner = inner(&pet);
        if !inner.dragged {
            return;
        }
        inner.home = Some(to);
    }
    // The store writes to disk on its own, shortly after the last change.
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
    inner(&pet).dragged = true;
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

    #[test]
    fn a_full_screen_app_hides_it_on_that_display_only() {
        let game = Some(rect(0, 0, 1920, 1080));
        assert!(covered(game, &screen(0)));
        assert!(!covered(game, &screen(1920)));
        assert!(!covered(None, &screen(0)));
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
            "full-screen: {:?}, composited: {}, {:?}",
            front.fullscreen(),
            front.composited(),
            platform::limits()
        );
    }
}
