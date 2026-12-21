//! Whether the user has stepped away: no keyboard or mouse input to any app for a while.

use std::time::Duration;

/// Time since the last keyboard or mouse input anywhere on the system, or `None` where this
/// platform can't tell (then the app never reports itself idle).
#[cfg(windows)]
pub fn system_idle() -> Option<Duration> {
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

    let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    // SAFETY: `info` is a LASTINPUTINFO with `cbSize` set, as GetLastInputInfo requires, and lives
    // for the call. GetTickCount takes nothing.
    let (ok, now) = unsafe { (GetLastInputInfo(&mut info).as_bool(), GetTickCount()) };
    // Both count milliseconds since boot in 32 bits, so the difference survives wrapping.
    ok.then(|| Duration::from_millis(u64::from(now.wrapping_sub(info.dwTime))))
}

#[cfg(not(windows))]
pub fn system_idle() -> Option<Duration> {
    None
}

/// Whether `since_input` without input counts as idle.
pub fn is_idle(since_input: Duration) -> bool {
    since_input >= Duration::from_secs(fireside_proto::IDLE_AFTER_SECS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_after_ten_minutes() {
        assert!(!is_idle(Duration::from_secs(599)));
        assert!(is_idle(Duration::from_secs(600)));
    }

    #[cfg(windows)]
    #[test]
    fn the_system_says_how_long_its_been() {
        // Whatever the machine is doing, the answer is a sane length of time.
        let idle = system_idle().expect("Windows always knows");
        assert!(idle < Duration::from_secs(50 * 86_400), "{idle:?}");
    }
}
