//! Scheduled messages: text the server posts for you at a later time, whether or not you're
//! connected then.
//!
//! [`ClientMsg::ScheduleText`](crate::ClientMsg::ScheduleText) is checked like a message sent now
//! (permission, channel, length) and stored. When it comes due the server checks again with your
//! roles at that moment, and posts it as an ordinary [`ServerMsg::Text`](crate::ServerMsg::Text)
//! under your current nickname, pings re-checked the same way. Slow mode and the flood limit
//! still apply: a message that comes due too soon after your last one waits its turn.
//!
//! One that can't go out stays in your list with [`ScheduledText::failed`] set until you cancel
//! it, so you find out even if you were away. A ban or prune deletes an identity's scheduled
//! messages.
//!
//! Every session of your identity gets the whole list as
//! [`ServerMsg::ScheduledTexts`](crate::ServerMsg::ScheduledTexts) after the welcome and after
//! any change.

use serde::{Deserialize, Serialize};

use crate::{ChannelId, RoleId};

pub type ScheduledId = i64;

/// Most messages one identity can have waiting on a server, failed ones included.
pub const MAX_SCHEDULED: usize = 25;
/// Furthest ahead a message can be scheduled.
pub const MAX_SCHEDULE_AHEAD_SECS: i64 = 30 * 86_400;
/// A time this far in the past is still accepted (and posts right away), so a slow clock or a
/// slow connection doesn't refuse "in 1 minute".
pub const SCHEDULE_GRACE_SECS: i64 = 60;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ScheduledText {
    pub id: ScheduledId,
    pub channel: ChannelId,
    pub body: String,
    /// Who it asks to ping, by UID, as given. Checked against the body when it's posted.
    pub pings: Vec<String>,
    pub role_pings: Vec<RoleId>,
    /// Unix seconds it goes out at (or went due at, if it failed).
    pub send_at: i64,
    /// Set if it came due and couldn't be posted.
    pub failed: Option<ScheduleFailure>,
}

/// Why a scheduled message wasn't posted.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleFailure {
    /// The channel was deleted.
    ChannelGone,
    /// You no longer have the Send messages permission.
    NoPermission,
    /// You were timed out (see [`crate::timeouts`]). Older versions read it as [`Self::Other`].
    TimedOut,
    /// A reason added in a later version than this one.
    #[serde(other)]
    Other,
}

impl std::fmt::Display for ScheduleFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ChannelGone => "the channel was deleted",
            Self::NoPermission => "you can no longer send messages there",
            Self::TimedOut => "you were timed out",
            Self::Other => "it couldn't be posted",
        })
    }
}

impl ScheduleFailure {
    /// Stable name for storage.
    pub fn word(self) -> &'static str {
        match self {
            Self::ChannelGone => "channel_gone",
            Self::NoPermission => "no_permission",
            Self::TimedOut => "timed_out",
            Self::Other => "other",
        }
    }

    pub fn from_word(word: &str) -> Option<Self> {
        match word {
            "channel_gone" => Some(Self::ChannelGone),
            "no_permission" => Some(Self::NoPermission),
            "timed_out" => Some(Self::TimedOut),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}

/// Checks a requested send time against `now` (both Unix seconds): `Ok` with the time to store
/// (a time within [`SCHEDULE_GRACE_SECS`] in the past becomes `now`), or why it's refused.
pub fn check_time(send_at: i64, now: i64) -> Result<i64, &'static str> {
    if send_at < now - SCHEDULE_GRACE_SECS {
        Err("that time has already passed")
    } else if send_at > now + MAX_SCHEDULE_AHEAD_SECS {
        Err("messages can be scheduled at most 30 days ahead")
    } else {
        Ok(send_at.max(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_from_a_newer_version_reads_as_other() {
        let mut buf = Vec::new();
        ciborium::into_writer(&"QuotaExceeded", &mut buf).unwrap();
        let read: ScheduleFailure = ciborium::from_reader(buf.as_slice()).unwrap();
        assert_eq!(read, ScheduleFailure::Other);
    }

    #[test]
    fn times_must_be_ahead_but_not_too_far() {
        let now = 1_800_000_000;
        assert_eq!(check_time(now + 60, now), Ok(now + 60));
        assert_eq!(check_time(now - 30, now), Ok(now));
        assert!(check_time(now - SCHEDULE_GRACE_SECS - 1, now).is_err());
        assert_eq!(check_time(now + MAX_SCHEDULE_AHEAD_SECS, now), Ok(now + MAX_SCHEDULE_AHEAD_SECS));
        assert!(check_time(now + MAX_SCHEDULE_AHEAD_SECS + 1, now).is_err());
    }

    #[test]
    fn failures_round_trip_through_storage() {
        for f in [ScheduleFailure::ChannelGone, ScheduleFailure::NoPermission, ScheduleFailure::TimedOut] {
            assert_eq!(ScheduleFailure::from_word(f.word()), Some(f));
        }
        assert_eq!(ScheduleFailure::from_word("nope"), None);
    }
}
