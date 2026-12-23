//! Timeouts: someone may look but not take part, for a while.
//!
//! While timed out, an identity connects, reads, searches and listens as before, and its direct
//! messages work, but it can't do anything other people on the server would see or hear: post,
//! edit, react, type, upload, schedule, run commands, change its profile, speak, share, play sounds
//! or use any moderation or administration power. It goes by identity, so by UID: every device,
//! every way in, and connections made during it.
//!
//! The server keeps the time, through restarts too, and says when it's over. Clients are told how
//! long is left rather than when it ends, since their clocks may be wrong, and only count down for
//! display. A timeout is over once the server says so, not when a client's count reaches zero.
//!
//! Timing someone out takes `TIMEOUT_MEMBERS` and outranking them, and never works on yourself or
//! the server's owner. Lifting or replacing one takes the same. A kick or a ban leaves it running.
//!
//! Only people with `TIMEOUT_MEMBERS` hear who is timed out and why, apart from the person
//! themselves. The reason is cleaned like that of a ban (see [`crate::bans::clean_reason`]).

use serde::{Deserialize, Serialize};

use crate::bans::BannedBy;
use crate::{ImageHash, RoleId};

/// First version with timeouts. An older client that's timed out is told in a
/// [`crate::ServerMsg::Error`].
pub const SINCE: u32 = 60;
/// Shortest and longest timeout, in seconds: a minute to four weeks. The server refuses others.
pub const MIN_SECS: u32 = 60;
pub const MAX_SECS: u32 = 28 * DAY;
/// Most timeouts in one [`crate::ServerMsg::Timeouts`]: a page of the longest still fits a frame.
pub const TIMEOUTS_PAGE: usize = 400;

const HOUR: u32 = 3600;
const DAY: u32 = 86_400;

/// Your own timeout.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct OwnTimeout {
    /// Seconds from when this was sent.
    pub left_secs: u32,
    /// Empty if none was given.
    #[serde(default)]
    pub reason: String,
}

/// Someone who's timed out, for people who may time out.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Timeout {
    pub uid: String,
    /// The nickname they last used here.
    pub nickname: String,
    #[serde(default)]
    pub avatar: Option<ImageHash>,
    /// Their roles, which decide who may lift it.
    #[serde(default)]
    pub roles: Vec<RoleId>,
    /// How long it was set for.
    pub secs: u32,
    /// Seconds from when this was sent.
    pub left_secs: u32,
    /// Empty if none was given.
    #[serde(default)]
    pub reason: String,
    /// `None` if it was the server's host.
    #[serde(default)]
    pub by: Option<BannedBy>,
}

/// `secs` in words, to at most two units and never less than there is: "1 hour 30 minutes",
/// "3 days", "1 minute" for anything under one.
pub fn in_words(secs: u32) -> String {
    // Rounded up to what's shown, so "1 minute" isn't said of a minute and a half.
    let unit = if secs > DAY { HOUR } else { 60 };
    let secs = (secs.max(1).div_ceil(unit)).saturating_mul(unit);
    let count = |n: u32, unit: &str| format!("{n} {unit}{}", if n == 1 { "" } else { "s" });
    let parts = [(secs / DAY, "day"), (secs % DAY / HOUR, "hour"), (secs % HOUR / 60, "minute")];
    let parts: Vec<String> = parts.into_iter().filter(|(n, _)| *n > 0).map(|(n, unit)| count(n, unit)).collect();
    parts.join(" ")
}

/// What someone who's timed out is told, in words, where there's no room to show it any other way.
pub fn notice(timeout: &OwnTimeout) -> String {
    let left = in_words(timeout.left_secs);
    let why = match crate::bans::clean_reason(&timeout.reason) {
        reason if reason.is_empty() => String::new(),
        reason => format!(" Reason: {reason}"),
    };
    format!("You're timed out on this server for {left}. You can read and listen, but not take part.{why}")
}

/// Why a new identity can't be signed in with the account of one that's timed out.
pub fn account_refusal(left_secs: u32) -> String {
    let left = in_words(left_secs);
    format!("Another identity with that account is timed out here for {left}. Use that one, or try again after that.")
}

/// What they're told in words when it's over, early or not.
pub const OVER: &str = "Your timeout is over. You can take part again.";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lengths_read_naturally_and_never_say_too_little() {
        for (secs, words) in [
            (0, "1 minute"),
            (1, "1 minute"),
            (60, "1 minute"),
            (61, "2 minutes"),
            (300, "5 minutes"),
            (3599, "1 hour"),
            (3600, "1 hour"),
            (5400, "1 hour 30 minutes"),
            (DAY, "1 day"),
            (DAY + 1, "1 day 1 hour"),
            (2 * DAY - 1, "2 days"),
            (7 * DAY, "7 days"),
            (MAX_SECS, "28 days"),
        ] {
            assert_eq!(in_words(secs), words, "{secs}");
        }
        assert!(!in_words(u32::MAX).is_empty());
    }

    #[test]
    fn a_page_of_the_longest_timeouts_fits_a_frame() {
        let fire = "\u{1F525}";
        let timeout = Timeout {
            uid: "u".repeat(27),
            nickname: fire.repeat(crate::MAX_NICKNAME_CHARS),
            avatar: Some([0xFF; 32]),
            roles: vec![i64::MAX; crate::MAX_ROLES],
            secs: MAX_SECS,
            left_secs: MAX_SECS,
            reason: fire.repeat(crate::bans::MAX_REASON_CHARS),
            by: Some(BannedBy { uid: "u".repeat(27), nickname: fire.repeat(crate::MAX_NICKNAME_CHARS) }),
        };
        let page = crate::ServerMsg::Timeouts {
            after: None,
            timeouts: vec![timeout; TIMEOUTS_PAGE],
            next: Some("u".repeat(27)),
        };
        assert!(crate::frame_len(&page) < crate::MAX_FRAME, "{}", crate::frame_len(&page));
    }
}
