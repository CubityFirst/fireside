//! Kicks, bans and the ban list.
//!
//! A kick ends every session of an identity, which may come straight back. A ban does too, and
//! the identity is refused from then on, by every way in, until the ban is lifted. Both go by
//! identity, so by UID; [`AdminAction::Kick`] and [`AdminAction::Ban`] name one of its sessions
//! instead, for peers before [`SINCE`].
//!
//! The server's owner (see [`crate::perms`]) can't be kicked or banned by anyone, whatever their
//! rank. Lifting a ban takes outranking the person, as banning them does: they keep their roles
//! and get them back with it.
//!
//! Only people with `BAN_MEMBERS` hear who is banned and why, apart from the person themselves.
//!
//! [`AdminAction::Kick`]: crate::AdminAction::Kick
//! [`AdminAction::Ban`]: crate::AdminAction::Ban

use serde::{Deserialize, Serialize};

use crate::{ImageHash, RoleId};

/// First version with the ban list, bans by UID and lifting bans. To these peers, no reason is an
/// empty one; older ones are sent [`KICKED`] or [`BANNED`] instead.
pub const SINCE: u32 = 46;
/// Longest reason kept, in characters. The rest is cut.
pub const MAX_REASON_CHARS: usize = 200;
/// Most bans in one [`crate::ServerMsg::Bans`]: a page of the longest still fits a frame.
pub const BANS_PAGE: usize = 400;
/// The reason servers before [`SINCE`] gave for a kick without one.
pub const KICKED: &str = "kicked by an admin";
/// The reason servers before [`SINCE`] gave, and stored, for a ban without one.
pub const BANNED: &str = "banned by an admin";

/// A banned identity, for people who may ban.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Ban {
    pub uid: String,
    /// The nickname they last used here.
    pub nickname: String,
    #[serde(default)]
    pub avatar: Option<ImageHash>,
    /// Roles they'd get back, which decide who may lift the ban.
    #[serde(default)]
    pub roles: Vec<RoleId>,
    /// Empty if none was given.
    #[serde(default)]
    pub reason: String,
    /// Unix seconds. `None` for a ban from before servers recorded it.
    #[serde(default)]
    pub at: Option<i64>,
    /// `None` for a ban from before servers recorded it.
    #[serde(default)]
    pub by: Option<BannedBy>,
}

/// Who made a ban.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct BannedBy {
    pub uid: String,
    /// Their nickname at the time.
    pub nickname: String,
}

/// A reason as it's stored and shown: one line of plain text, at most [`MAX_REASON_CHARS`] long.
/// Line breaks and other control characters become spaces, and characters that reorder the text
/// around them go. Never fails: a reason isn't worth refusing a ban over.
pub fn clean_reason(raw: &str) -> String {
    let mut out = String::new();
    let mut chars = 0;
    let mut gap = false;
    for c in raw.chars().filter(|c| !crate::profile::is_bidi_control(*c)) {
        if c.is_control() || c.is_whitespace() {
            gap = !out.is_empty();
            continue;
        }
        let needed = if gap { 2 } else { 1 };
        if chars + needed > MAX_REASON_CHARS {
            break;
        }
        if std::mem::take(&mut gap) {
            out.push(' ');
        }
        out.push(c);
        chars += needed;
    }
    out
}

/// The reason someone gave, or `None` where there's only what older servers put for no reason.
pub fn given(reason: &str) -> Option<&str> {
    Some(reason.trim()).filter(|r| !r.is_empty() && *r != KICKED && *r != BANNED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_are_one_bounded_line_of_plain_text() {
        assert_eq!(clean_reason("  posting\r\n\tthe same   link \u{1b}[31m\0 "), "posting the same link [31m");
        assert_eq!(clean_reason("a\u{202E}b\u{2066}c"), "abc");
        assert_eq!(clean_reason(" \n "), "");
        assert_eq!(clean_reason(&"é".repeat(500)).chars().count(), MAX_REASON_CHARS);
        // A space never ends up last.
        let edge = format!("{} b", "a".repeat(MAX_REASON_CHARS - 1));
        assert_eq!(clean_reason(&edge), "a".repeat(MAX_REASON_CHARS - 1));
    }

    #[test]
    fn older_servers_words_for_no_reason_arent_one() {
        for none in ["", "  ", KICKED, BANNED] {
            assert_eq!(given(none), None);
        }
        assert_eq!(given(" spam "), Some("spam"));
    }

    #[test]
    fn a_page_of_the_longest_bans_fits_a_frame() {
        let ban = Ban {
            uid: "u".repeat(27),
            nickname: "\u{1F525}".repeat(crate::MAX_NICKNAME_CHARS),
            avatar: Some([0xFF; 32]),
            roles: vec![i64::MAX; crate::MAX_ROLES],
            reason: "\u{1F525}".repeat(MAX_REASON_CHARS),
            at: Some(i64::MAX),
            by: Some(BannedBy { uid: "u".repeat(27), nickname: "\u{1F525}".repeat(crate::MAX_NICKNAME_CHARS) }),
        };
        let page = crate::ServerMsg::Bans { after: None, bans: vec![ban; BANS_PAGE], next: Some("u".repeat(27)) };
        assert!(crate::frame_len(&page) < crate::MAX_FRAME, "{}", crate::frame_len(&page));
    }

    #[test]
    fn a_ban_without_details_still_reads() {
        #[derive(Serialize)]
        struct Bare {
            uid: String,
            nickname: String,
        }
        let mut buf = Vec::new();
        ciborium::into_writer(&Bare { uid: "u".into(), nickname: "n".into() }, &mut buf).unwrap();
        let ban: Ban = ciborium::from_reader(buf.as_slice()).unwrap();
        assert_eq!((ban.reason.as_str(), ban.at, ban.by), ("", None, None));
    }
}
