//! Per-channel slow mode: how often one identity may post in a text channel.
//!
//! The server enforces it. A [`ClientMsg::SendText`](crate::ClientMsg::SendText) that comes too
//! soon gets [`ServerMsg::TextTooSoon`](crate::ServerMsg::TextTooSoon) with the wait, and nothing
//! is stored. Whoever has `BYPASS_SLOW_MODE` in the channel is exempt.

use serde::{Deserialize, Serialize};

/// Longest slow mode interval a server accepts, in seconds (6 hours). Longer values are clamped.
pub const MAX_SLOW_MODE_SECS: u32 = 6 * 60 * 60;

/// The intervals the client offers, like Discord's. `0` is off.
pub const PRESETS: [u32; 14] = [0, 5, 10, 15, 30, 60, 120, 300, 600, 900, 1800, 3600, 7200, 21600];

/// Why a text message was refused for coming too soon.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextLimit {
    /// The channel's slow mode: one message per interval, per identity.
    SlowMode,
    /// Too many messages too quickly on this connection, in any channel.
    Flood,
}

/// Clamps an interval to what servers accept.
pub fn clamp(secs: u32) -> u32 {
    secs.min(MAX_SLOW_MODE_SECS)
}

/// A short interval label: `Off`, `5s`, `1m`, `2h`, or `1m 30s` for values between presets.
pub fn label(secs: u32) -> String {
    if secs == 0 {
        return "Off".to_owned();
    }
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    let parts: Vec<String> =
        [(h, "h"), (m, "m"), (s, "s")].iter().filter(|(n, _)| *n > 0).map(|(n, unit)| format!("{n}{unit}")).collect();
    parts.join(" ")
}

/// The same interval in words, for tooltips and hints: `30 seconds`, `1 minute`, `6 hours`.
pub fn describe(secs: u32) -> String {
    let unit = |n: u32, one: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") };
    match secs {
        0 => "off".to_owned(),
        s if s % 3600 == 0 => unit(s / 3600, "hour"),
        s if s % 60 == 0 => unit(s / 60, "minute"),
        s => unit(s, "second"),
    }
}

/// A countdown for `ms` milliseconds left, rounded up to whole seconds: `12s`, `4m 05s`,
/// `5h 59m`.
pub fn countdown(ms: u64) -> String {
    let secs = ms.div_ceil(1000);
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {:02}s", secs / 60, secs % 60),
        _ => format!("{}h {:02}m", secs / 3600, secs / 60 % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_are_sorted_and_within_the_limit() {
        assert!(PRESETS.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(*PRESETS.last().unwrap(), MAX_SLOW_MODE_SECS);
        assert_eq!(clamp(u32::MAX), MAX_SLOW_MODE_SECS);
        assert_eq!(clamp(30), 30);
    }

    #[test]
    fn labels() {
        let labels: Vec<String> = PRESETS.iter().map(|&s| label(s)).collect();
        assert_eq!(labels, ["Off", "5s", "10s", "15s", "30s", "1m", "2m", "5m", "10m", "15m", "30m", "1h", "2h", "6h"]);
        assert_eq!(label(90), "1m 30s");
        assert_eq!(describe(30), "30 seconds");
        assert_eq!(describe(60), "1 minute");
        assert_eq!(describe(21600), "6 hours");
        assert_eq!(describe(90), "90 seconds");
    }

    #[test]
    fn countdowns_round_up() {
        assert_eq!(countdown(0), "0s");
        assert_eq!(countdown(1), "1s");
        assert_eq!(countdown(12_000), "12s");
        assert_eq!(countdown(12_001), "13s");
        assert_eq!(countdown(245_000), "4m 05s");
        assert_eq!(countdown(21_599_000), "5h 59m");
    }
}
