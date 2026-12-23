//! The audit log: who kicked, banned, unbanned or [timed out](crate::timeouts) whom, who changed which
//! channels and categories, and what was decided about messages [AutoMod](crate::automod) held.
//!
//! The server writes an entry once a change has happened, whichever way it was asked for (the app,
//! IRC, or the host's command line for timeouts), and keeps it for [`KEPT_DAYS`]. Nobody can edit or
//! delete entries. Names are as they were at the time, so an entry still reads once the person or
//! channel is gone.
//!
//! Only people with [`VIEW_AUDIT_LOG`] can read it. It holds the reasons for kicks, bans and timeouts,
//! and the names, topics and overrides of every channel, including ones the reader can't see. It has
//! the words AutoMod found in a message, but never the message.
//!
//! Entries are flat rather than an enum with fields, and [`AuditKind`] and [`AuditField`] have an
//! `Unknown` variant, so later versions can log more without older apps losing the page it's on.
//!
//! [`VIEW_AUDIT_LOG`]: crate::Permissions::VIEW_AUDIT_LOG

use serde::{Deserialize, Serialize};

use crate::{ChannelKind, Permissions};

/// First version with the audit log and its permission.
pub const SINCE: u32 = 57;
/// Most entries in one [`crate::ServerMsg::AuditLog`]: a page of the longest still fits a frame.
pub const PAGE: usize = 50;
/// How long the server keeps entries, in days.
pub const KEPT_DAYS: u32 = 90;
/// Most entries the server keeps. The oldest go first.
pub const MAX_ENTRIES: usize = 100_000;

/// What an entry says happened.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuditKind {
    Kick,
    Ban,
    Unban,
    /// Has an [`AuditField::Timeout`], from how long the one it replaced was for to how long this one
    /// is, and an [`AuditField::TimeoutLeft`] if it replaced one. These three are from
    /// [`crate::timeouts::SINCE`] on.
    TimedOut,
    /// Someone ended a timeout before its time. Has how long it was for, and what was left of it.
    TimeoutLifted,
    /// A timeout's time was up. Has how long it was for.
    TimeoutEnded,
    ChannelCreated,
    /// Its name, topic, slow mode or bitrate: see [`AuditEntry::changes`].
    ChannelUpdated,
    ChannelDeleted,
    /// To another category if [`AuditEntry::changes`] has an [`AuditField::Category`], else only
    /// to another place in the list.
    ChannelMoved,
    /// The override of [`AuditEntry::role`] in it changed: one [`AuditField::Permission`] for each
    /// permission.
    ChannelPermissions,
    CategoryCreated,
    /// Has an [`AuditField::Name`].
    CategoryRenamed,
    CategoryDeleted,
    CategoryMoved,
    /// A message AutoMod held from [`AuditEntry::target`] was let into [`AuditEntry::place`]. It has
    /// the words it was held for. These four are from [`crate::automod::SINCE`] on.
    HeldApproved,
    /// The same, but it was deleted.
    HeldDeclined,
    /// Its author deleted it before anyone decided.
    HeldWithdrawn,
    /// Words were put on AutoMod's list or taken off it.
    AutomodWords,
    /// Something a newer server logs.
    #[serde(other)]
    Unknown,
}

impl AuditKind {
    /// Every kind this version knows.
    pub const ALL: [Self; 19] = [
        Self::Kick,
        Self::Ban,
        Self::Unban,
        Self::TimedOut,
        Self::TimeoutLifted,
        Self::TimeoutEnded,
        Self::ChannelCreated,
        Self::ChannelUpdated,
        Self::ChannelDeleted,
        Self::ChannelMoved,
        Self::ChannelPermissions,
        Self::CategoryCreated,
        Self::CategoryRenamed,
        Self::CategoryDeleted,
        Self::CategoryMoved,
        Self::HeldApproved,
        Self::HeldDeclined,
        Self::HeldWithdrawn,
        Self::AutomodWords,
    ];

    /// Stable machine name, for the database.
    pub fn key(self) -> &'static str {
        match self {
            Self::Kick => "kick",
            Self::Ban => "ban",
            Self::Unban => "unban",
            Self::TimedOut => "timeout",
            Self::TimeoutLifted => "timeout_lifted",
            Self::TimeoutEnded => "timeout_ended",
            Self::ChannelCreated => "channel_created",
            Self::ChannelUpdated => "channel_updated",
            Self::ChannelDeleted => "channel_deleted",
            Self::ChannelMoved => "channel_moved",
            Self::ChannelPermissions => "channel_permissions",
            Self::CategoryCreated => "category_created",
            Self::CategoryRenamed => "category_renamed",
            Self::CategoryDeleted => "category_deleted",
            Self::CategoryMoved => "category_moved",
            Self::HeldApproved => "held_approved",
            Self::HeldDeclined => "held_declined",
            Self::HeldWithdrawn => "held_withdrawn",
            Self::AutomodWords => "automod_words",
            Self::Unknown => "unknown",
        }
    }

    /// The inverse of [`Self::key`]. Names this version doesn't know are [`Self::Unknown`].
    pub fn from_key(key: &str) -> Self {
        Self::ALL.into_iter().find(|k| k.key() == key).unwrap_or(Self::Unknown)
    }
}

/// Which entries to list.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AuditFilter {
    /// Kicks, bans, lifted bans and timeouts.
    Members,
    /// Channels and categories.
    Channels,
    /// Decisions about messages AutoMod held, and changes to its list. A server from before
    /// [`crate::automod::SINCE`] takes it for [`Self::All`].
    Automod,
    /// Everything. Also what a server makes of a filter it doesn't know.
    #[default]
    #[serde(other)]
    All,
}

impl AuditFilter {
    pub fn includes(self, kind: AuditKind) -> bool {
        let of = match kind {
            AuditKind::Kick
            | AuditKind::Ban
            | AuditKind::Unban
            | AuditKind::TimedOut
            | AuditKind::TimeoutLifted
            | AuditKind::TimeoutEnded => Self::Members,
            AuditKind::ChannelCreated
            | AuditKind::ChannelUpdated
            | AuditKind::ChannelDeleted
            | AuditKind::ChannelMoved
            | AuditKind::ChannelPermissions
            | AuditKind::CategoryCreated
            | AuditKind::CategoryRenamed
            | AuditKind::CategoryDeleted
            | AuditKind::CategoryMoved => Self::Channels,
            AuditKind::HeldApproved | AuditKind::HeldDeclined | AuditKind::HeldWithdrawn | AuditKind::AutomodWords => {
                Self::Automod
            }
            AuditKind::Unknown => Self::All,
        };
        self == Self::All || self == of
    }
}

/// Someone or something an entry names, as it was called at the time.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AuditSubject {
    /// A person's UID, or the id of a channel, category or role in decimal.
    pub id: String,
    /// Their nickname, or its name (without a `#`).
    pub name: String,
}

/// What about a channel or category changed.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuditField {
    /// The values are names.
    Name,
    /// The values are topics, empty for none.
    Topic,
    /// The values are seconds in decimal, `0` for off.
    SlowMode,
    /// The values are bits per second in decimal.
    Bitrate,
    /// The values are category names, empty for none.
    Category,
    /// Whether [`AuditEntry::role`] has [`AuditChange::permission`] there. The values are
    /// [`ALLOW`], [`DENY`] or [`INHERIT`].
    Permission,
    /// A word or phrase on AutoMod's list: `new` if it was added or found in a message, `old` if it
    /// was taken off. At most [`MAX_WORDS`] of each.
    Word,
    /// How many more words than those there were, in decimal: `old` and `new` as for [`Self::Word`].
    MoreWords,
    /// How long a timeout is for. The values are seconds in decimal, `0` for no timeout.
    Timeout,
    /// How much was left of the timeout that ended or was replaced, as `old`, in seconds in decimal.
    /// `new` is `0`.
    TimeoutLeft,
    /// Something a newer server logs.
    #[serde(other)]
    Unknown,
}

/// Most words an entry lists as added, and as taken off. It only counts the rest.
pub const MAX_WORDS: usize = 20;
/// An override allows the permission.
pub const ALLOW: &str = "allow";
/// An override denies the permission.
pub const DENY: &str = "deny";
/// Nothing is overridden: the role's server-wide permission counts.
pub const INHERIT: &str = "inherit";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AuditChange {
    pub field: AuditField,
    /// The one bit an [`AuditField::Permission`] is about.
    #[serde(default)]
    pub permission: Permissions,
    pub old: String,
    pub new: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    /// Newer entries have higher ids. Never used again.
    pub id: i64,
    /// Unix seconds.
    pub at: i64,
    /// Who did it. With nobody behind it, the id is empty and the name says what did it, for reading
    /// only: the server's host with its command line, or the server itself.
    pub by: AuditSubject,
    pub kind: AuditKind,
    /// The person, channel or category it was done to.
    pub target: AuditSubject,
    /// What kind of channel `target` is, or `place`, if either is one.
    #[serde(default)]
    pub channel: Option<ChannelKind>,
    /// The channel a message AutoMod held was sent in.
    #[serde(default)]
    pub place: Option<AuditSubject>,
    /// Whose override changed, for [`AuditKind::ChannelPermissions`].
    #[serde(default)]
    pub role: Option<AuditSubject>,
    /// Why someone was kicked, banned or timed out. Empty if no reason was given.
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub changes: Vec<AuditChange>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read<T: serde::de::DeserializeOwned>(value: &impl Serialize) -> T {
        let mut buf = Vec::new();
        ciborium::into_writer(value, &mut buf).unwrap();
        ciborium::from_reader(buf.as_slice()).unwrap()
    }

    #[test]
    fn kinds_go_by_their_keys() {
        for kind in AuditKind::ALL {
            assert_eq!(AuditKind::from_key(kind.key()), kind);
        }
        assert_eq!(AuditKind::from_key("moon_landing"), AuditKind::Unknown);
    }

    #[test]
    fn every_kind_is_in_one_filter() {
        for kind in AuditKind::ALL {
            assert!(AuditFilter::All.includes(kind));
            let some = [AuditFilter::Members, AuditFilter::Channels, AuditFilter::Automod];
            assert_eq!(some.iter().filter(|f| f.includes(kind)).count(), 1, "{kind:?}");
        }
    }

    #[test]
    fn what_a_newer_peer_adds_still_reads() {
        assert_eq!(read::<AuditKind>(&"MoonLanding"), AuditKind::Unknown);
        assert_eq!(read::<AuditField>(&"Gravity"), AuditField::Unknown);
        assert_eq!(read::<AuditFilter>(&"Moons"), AuditFilter::All);
        for filter in [AuditFilter::All, AuditFilter::Members, AuditFilter::Channels, AuditFilter::Automod] {
            assert_eq!(read::<AuditFilter>(&filter), filter);
        }
    }

    #[test]
    fn a_page_of_the_longest_entries_fits_a_frame() {
        let long = |n| "\u{1F525}".repeat(n);
        let subject = |n| AuditSubject { id: "u".repeat(27), name: long(n) };
        let change = |field, n| AuditChange { field, permission: Permissions(u64::MAX), old: long(n), new: long(n) };
        // More than any one kind has.
        let mut changes = vec![
            change(AuditField::Name, crate::MAX_CHANNEL_NAME_CHARS),
            change(AuditField::Topic, crate::MAX_TOPIC_CHARS),
            change(AuditField::SlowMode, 5),
            change(AuditField::Bitrate, 5),
            change(AuditField::Category, crate::MAX_CATEGORY_NAME_CHARS),
        ];
        changes.extend(crate::perms::CHANNEL_PERMISSIONS.iter().map(|_| change(AuditField::Permission, 7)));
        // Each has only one side.
        let word = AuditChange { old: String::new(), ..change(AuditField::Word, crate::automod::MAX_WORD_CHARS) };
        let words = vec![word; 2 * MAX_WORDS + 1];
        let entry = AuditEntry {
            id: i64::MAX,
            at: i64::MAX,
            by: subject(crate::MAX_NICKNAME_CHARS),
            kind: AuditKind::ChannelPermissions,
            target: subject(crate::MAX_CHANNEL_NAME_CHARS),
            channel: Some(ChannelKind::Voice),
            place: Some(subject(crate::MAX_CHANNEL_NAME_CHARS)),
            role: Some(subject(crate::perms::MAX_ROLE_NAME_CHARS)),
            reason: long(crate::bans::MAX_REASON_CHARS),
            changes,
        };
        for entry in [AuditEntry { changes: words, ..entry.clone() }, entry] {
            let page = crate::ServerMsg::AuditLog {
                before: Some(i64::MAX),
                filter: AuditFilter::Channels,
                entries: vec![entry; PAGE],
                next: Some(i64::MAX),
            };
            assert!(crate::frame_len(&page) < crate::MAX_FRAME, "{}", crate::frame_len(&page));
        }
    }
}
