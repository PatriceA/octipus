//! Whether the user is away from this computer: the screen is locked, or
//! there has been no keyboard or mouse input for a while. The webview holds
//! its notifications meanwhile and sums them up on return
//! (`web/lib/away.ts`).
//!
//! Each system is asked its own way (`away/linux.rs`, `away/windows.rs`,
//! `away/macos.rs`). What a system cannot say counts as present, so a
//! notification is never held on a guess.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter as _, Manager as _, State};

use crate::companion::MAIN_WINDOW;

#[cfg(target_os = "linux")]
#[path = "away/linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "away/macos.rs"]
mod platform;
#[cfg(windows)]
#[path = "away/windows.rs"]
mod platform;
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod platform {
    pub struct Source;
    impl Source {
        pub fn new(_idle_after: std::time::Duration) -> Self {
            Self
        }
        pub fn sample(&mut self) -> super::Sample {
            super::Sample::default()
        }
    }
}

/// No input for this long is away.
const IDLE_AFTER: Duration = Duration::from_secs(5 * 60);
const EVERY: Duration = Duration::from_secs(5);
const EVENT: &str = "companion:away";

/// What the system says right now; `None` where it cannot say.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sample {
    /// Time since the last keyboard or mouse input.
    pub idle: Option<Duration>,
    /// The screen is locked, or another user has it.
    pub locked: Option<bool>,
}

/// What the webview is told.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Presence {
    pub away: bool,
    /// How long there had been no input when this was read; 0 while present.
    pub idle_seconds: u64,
    /// Whether this computer can tell how long there was no input.
    pub sees_idle: bool,
    /// Whether it can tell that the screen is locked.
    pub sees_lock: bool,
}

impl Sample {
    fn presence(self) -> Presence {
        let away = self.locked == Some(true) || self.idle.is_some_and(|idle| idle >= IDLE_AFTER);
        Presence {
            away,
            idle_seconds: self.idle.filter(|_| away).map_or(0, |idle| idle.as_secs()),
            sees_idle: self.idle.is_some(),
            sees_lock: self.locked.is_some(),
        }
    }
}

/// The idle time of a later look alone is no news.
fn is_news(before: Presence, now: Presence) -> bool {
    (before.away, before.sees_idle, before.sees_lock) != (now.away, now.sees_idle, now.sees_lock)
}

/// The last look, for a webview that loads later.
#[derive(Default)]
pub struct Away(Mutex<Presence>);

fn last(state: &Away) -> MutexGuard<'_, Presence> {
    state.0.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The last look: whether the user is away.
pub fn is_away(app: &AppHandle) -> bool {
    app.try_state::<Away>()
        .is_some_and(|state| last(&state).away)
}

/// Watch for as long as the app runs.
pub fn setup(app: &AppHandle) {
    app.manage(Away::default());
    let app = app.clone();
    thread::spawn(move || {
        let mut source = platform::Source::new(IDLE_AFTER);
        loop {
            let now = source.sample().presence();
            let before = std::mem::replace(&mut *last(&app.state::<Away>()), now);
            if is_news(before, now) {
                if let Err(e) = app.emit_to(MAIN_WINDOW, EVENT, now) {
                    log::warn!("could not tell the window whether the user is away: {e}");
                }
            }
            thread::sleep(EVERY);
        }
    });
}

#[tauri::command]
pub fn companion_away(state: State<'_, Away>) -> Presence {
    *last(&state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(idle: Option<u64>, locked: Option<bool>) -> Presence {
        Sample {
            idle: idle.map(Duration::from_secs),
            locked,
        }
        .presence()
    }

    #[test]
    fn a_locked_screen_or_a_long_quiet_is_away() {
        assert!(sample(Some(0), Some(true)).away);
        assert!(sample(None, Some(true)).away);
        assert!(sample(Some(300), Some(false)).away);
        assert!(sample(Some(300), None).away);
        assert!(!sample(Some(299), Some(false)).away);
    }

    #[test]
    fn what_cannot_be_said_counts_as_present() {
        assert_eq!(sample(None, None), Presence::default());
        assert!(!sample(None, Some(false)).away);
    }

    #[test]
    fn only_a_change_is_news() {
        let present = sample(Some(1), Some(false));
        assert!(!is_news(present, sample(Some(200), Some(false))));
        assert!(!is_news(
            sample(Some(400), Some(false)),
            sample(Some(405), Some(false))
        ));
        assert!(is_news(present, sample(Some(400), Some(false))));
        assert!(is_news(present, sample(None, Some(false))));
    }

    /// Each system's calls answer without failing. What they say depends on
    /// the machine; a desktop Windows or macOS always knows the idle time.
    #[test]
    fn this_system_can_be_asked() {
        let seen = platform::Source::new(IDLE_AFTER).sample();
        println!("{seen:?}");
        #[cfg(any(windows, target_os = "macos"))]
        assert!(seen.idle.is_some(), "no idle time: {seen:?}");
    }
}
