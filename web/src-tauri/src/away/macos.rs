//! macOS: the last input of the login session, and whether its screen is
//! locked. Neither needs a permission from the user.

use std::time::Duration;

use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFString, CFType};
use objc2_core_graphics::{
    CGEventSource, CGEventSourceStateID, CGEventType, CGSessionCopyCurrentDictionary,
};

use super::Sample;

/// `kCGAnyInputEventType`: keyboard, mouse and tablet alike.
const ANY_INPUT: CGEventType = CGEventType(u32::MAX);

pub struct Source;

impl Source {
    pub fn new(_idle_after: Duration) -> Self {
        Self
    }

    pub fn sample(&mut self) -> Sample {
        Sample {
            idle: idle(),
            locked: locked(),
        }
    }
}

fn idle() -> Option<Duration> {
    let seconds = CGEventSource::seconds_since_last_event_type(
        CGEventSourceStateID::CombinedSessionState,
        ANY_INPUT,
    );
    Duration::try_from_secs_f64(seconds).ok()
}

/// Locked, or another user is at the screen (fast user switching).
fn locked() -> Option<bool> {
    let session: objc2_core_foundation::CFRetained<CFDictionary> =
        CGSessionCopyCurrentDictionary()?;
    // SAFETY: the session dictionary's keys are strings and its values CF objects.
    let session = unsafe { session.cast_unchecked::<CFString, CFType>() };
    let flag = |key: &str| {
        let value = session.get(&CFString::from_str(key))?;
        value
            .downcast_ref::<CFBoolean>()
            .map(CFBoolean::as_bool)
            .or_else(|| {
                value
                    .downcast_ref::<CFNumber>()
                    .and_then(CFNumber::as_i64)
                    .map(|n| n != 0)
            })
    };
    // The lock key is there only while the screen is locked.
    Some(
        flag("CGSSessionScreenIsLocked") == Some(true)
            || flag("kCGSSessionOnConsoleKey") == Some(false),
    )
}
