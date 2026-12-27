//! Windows: the last input of this session, and whether its screen is locked.

use std::mem::size_of;
use std::ptr::null_mut;
use std::time::Duration;

use windows_sys::Win32::System::RemoteDesktop::{
    WTSActive, WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW,
    WTS_CURRENT_SERVER_HANDLE, WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK,
};
use windows_sys::Win32::System::SystemInformation::GetTickCount;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

use super::Sample;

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
    let mut info = LASTINPUTINFO {
        cbSize: size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: `info` is a LASTINPUTINFO with its size set, as the call asks.
    if unsafe { GetLastInputInfo(&mut info) } == 0 {
        return None;
    }
    // SAFETY: takes nothing and cannot fail.
    let now = unsafe { GetTickCount() };
    Some(since(now, info.dwTime))
}

/// Both ticks count milliseconds since the start and wrap together. Injected
/// input can carry a tick a little ahead of ours: that is "just now", not 49 days.
fn since(now: u32, last: u32) -> Duration {
    let ago = now.wrapping_sub(last);
    Duration::from_millis(u64::from(if ago > u32::MAX / 2 { 0 } else { ago }))
}

/// Locked, or not the session on screen (another user, a dropped remote desktop).
fn locked() -> Option<bool> {
    let mut buffer: *mut u16 = null_mut();
    let mut bytes = 0u32;
    // SAFETY: both out-pointers are to locals; the buffer is freed below.
    let ok = unsafe {
        WTSQuerySessionInformationW(
            WTS_CURRENT_SERVER_HANDLE,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut buffer,
            &mut bytes,
        )
    };
    if ok == 0 || buffer.is_null() {
        return None;
    }
    let level = if bytes as usize >= size_of::<WTSINFOEXW>() {
        // SAFETY: the buffer holds at least a WTSINFOEXW, and is copied out
        // before it is freed. Level 1 is what the union then holds.
        unsafe {
            let info = buffer.cast::<WTSINFOEXW>().read_unaligned();
            (info.Level == 1).then_some(info.Data.WTSInfoExLevel1)
        }
    } else {
        None
    };
    // SAFETY: the buffer came from WTSQuerySessionInformationW.
    unsafe { WTSFreeMemory(buffer.cast()) };
    let level = level?;
    if level.SessionState != WTSActive {
        return Some(true);
    }
    match level.SessionFlags as u32 {
        WTS_SESSIONSTATE_LOCK => Some(true),
        WTS_SESSIONSTATE_UNLOCK => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tick_wraps_and_may_run_ahead() {
        assert_eq!(since(5_000, 2_000), Duration::from_secs(3));
        assert_eq!(since(1_000, u32::MAX - 999), Duration::from_secs(2));
        assert_eq!(since(2_000, 2_005), Duration::ZERO);
    }
}
