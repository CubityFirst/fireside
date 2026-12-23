//! Fireside wire protocol.
//!
//! One QUIC connection per server carries everything:
//!
//! - **Control stream**: the first bidirectional stream the client opens. Length-prefixed
//!   [CBOR](https://cbor.io) frames of [`ClientMsg`] and [`ServerMsg`] (see [`read_frame`] /
//!   [`write_frame`]). Reliable and ordered.
//! - **Voice**: unreliable QUIC datagrams (see [`voice`]). A late voice packet is useless, so
//!   nothing is retransmitted.
//! - **Video** (screen shares and cameras): one QUIC unidirectional stream per encoded video
//!   frame (see [`video`]). A screen share's sound goes in datagrams (see [`stream_sound`]).
//! - **Files, pictures and sound clips**: a lower-priority stream each way, so chat doesn't wait
//!   behind them (see [`bulk`]). With older peers, and browsers, they're on the control stream.
//!
//! The handshake is one round trip: the client's [`ClientMsg::Hello`] carries a signature over
//! TLS exported keying material (label [`AUTH_EXPORTER_LABEL`]), and the server answers with
//! [`ServerMsg::Welcome`] or [`ServerMsg::Rejected`].
//!
//! ## Browsers (WebTransport)
//!
//! Browsers can't open raw QUIC connections, so a server with its web side turned on also
//! accepts WebTransport over HTTP/3 on the same UDP port (ALPN `h3`, path [`WEBTRANSPORT_PATH`]).
//! Frames and voice datagrams are the same. Browsers can't read TLS keying material, so the
//! handshake gains a round trip: the client sends [`ClientMsg::Challenge`] first, the server
//! answers [`ServerMsg::Challenge`] with a random nonce, and the `Hello` signature covers
//! [`web_auth_material`] instead of the exporter output.
//!
//! # Mixed versions
//!
//! Clients and servers don't have to match. Each side says its [`PROTOCOL_VERSION`] (the client
//! in [`ClientMsg::Hello`], the server in [`ServerMsg::Welcome`]) and they talk as long as both
//! are at least [`MIN_PROTOCOL_VERSION`]. Each just uses the features both have: a client hides
//! what the server is too old for, and an old client never learns about newer features at all.
//!
//! That works because control frames are self-describing (structs are maps keyed by field name,
//! enum variants go by name), so changes stay readable by older and newer peers if they follow
//! these rules:
//!
//! - **New message**: add a [`ClientMsg`] or [`ServerMsg`] variant. A peer that doesn't know it
//!   gets [`FrameError::Unknown`] for that one frame and carries on. A server also answers an
//!   unknown request with [`ServerMsg::Error`], so nobody waits forever; a client should still
//!   not offer a feature the server's version lacks.
//! - **New field**: give it `#[serde(default)]` (an `Option` defaults to `None` without it).
//!   Older peers ignore it; newer peers fill in the default when an older one leaves it out.
//! - **New variant of an enum carried inside other data** (like [`ChannelKind`] in a channel
//!   list): an older peer can't read the whole message that holds it. Either give the enum an
//!   `#[serde(other)]` unit variant before anyone relies on it, or have the sender leave the new
//!   value out for peers below the version that added it.
//! - **Never** rename or retype a field or variant that's already out; add a new one instead
//!   (or keep the wire name with `#[serde(rename = "...")]`).
//!
//! Bump [`PROTOCOL_VERSION`] whenever a feature lands, so peers can tell what the other side
//! has. Raise [`MIN_PROTOCOL_VERSION`] only to drop support for old peers on purpose.
//!
//! Before version 16 the control stream was positional [postcard], under ALPN [`LEGACY_ALPN`];
//! servers still answer those clients with a readable "update" rejection (see
//! [`legacy_rejection`]).
//!
//! [postcard]: https://docs.rs/postcard

use std::collections::{HashMap, hash_map::Entry};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub mod attachment;
pub mod audit;
pub mod automod;
pub mod av1;
pub mod bans;
pub mod bulk;
pub mod channel_link;
pub mod dm;
pub mod emoji;
pub mod gifs;
pub mod image;
pub mod integration;
pub mod mention;
pub mod perms;
pub mod pins;
pub mod profile;
pub mod reaction;
pub mod reads;
pub mod reply;
pub mod role_color;
pub mod role_icon;
pub mod scheduled;
pub mod search;
pub mod sign_in;
pub mod slow_mode;
pub mod sound;
pub mod stream_sound;
pub mod timeouts;
pub mod video;
pub mod voice;

/// This build's protocol version. Bumped whenever a feature lands, compatible or not (see the
/// crate docs on mixed versions).
pub const PROTOCOL_VERSION: u32 = timeouts::SINCE;
/// Oldest peer version this build talks to. Servers refuse older clients with
/// [`RejectReason::VersionMismatch`]; clients leave older servers. 22 made video multi-stream
/// (cameras), renaming the screen-share messages, so older peers can't share or watch with it.
pub const MIN_PROTOCOL_VERSION: u32 = 22;
/// First version where voice channels have a text chat. Everything here about a text channel's
/// messages goes for a voice channel's too, with the same permissions: whoever can see the channel
/// can read its chat, in the call or not, and `SEND_MESSAGES` lets them write. Older clients aren't
/// told about these chats, and older servers refuse to do anything with them.
pub const VOICE_CHAT_SINCE: u32 = 43;
/// First version where anyone may send [`ClientMsg::FetchMembers`], so the member list can show
/// who's offline. Older servers answer only those with `ASSIGN_ROLES`.
pub const MEMBER_LIST_VERSION: u32 = 27;
/// QUIC ALPN identifier for the self-describing control stream (version 16 on). Stays put as
/// features are added; see the crate docs on mixed versions.
pub const ALPN: &[u8] = b"fireside/2";
/// ALPN identifier of the positional postcard protocol (versions up to 15). Servers accept it
/// only to tell those clients to update (see [`legacy_rejection`]); clients offer it only to
/// recognise an old server and say so.
pub const LEGACY_ALPN: &[u8] = b"fireside/1";
/// Default UDP port for servers.
pub const DEFAULT_PORT: u16 = 7710;
/// TLS exporter label for binding identity signatures to a connection.
pub const AUTH_EXPORTER_LABEL: &[u8] = b"EXPORTER-fireside-auth";
/// Length of exported keying material that gets signed.
pub const AUTH_EXPORTER_LEN: usize = 32;
/// TLS server name clients send. Certificates are pinned by fingerprint, not by name, so this is
/// a constant rather than the host name.
pub const TLS_SERVER_NAME: &str = "fireside";
/// ALPN for HTTP/3, which carries WebTransport sessions from browsers.
pub const H3_ALPN: &[u8] = b"h3";
/// URL path of the WebTransport endpoint: `https://<host>:<port>/fireside`.
pub const WEBTRANSPORT_PATH: &str = "/fireside";
/// Largest control frame either side accepts.
pub const MAX_FRAME: usize = 1 << 20;
/// Longest text message body, in bytes.
pub const MAX_TEXT_LEN: usize = 4000;
/// Most people one message can ping by name (see [`TextMessage::pings`]).
pub const MAX_PINGS: usize = 50;
/// Longest nickname, in characters.
pub const MAX_NICKNAME_CHARS: usize = 32;
/// Longest server name, in characters.
pub const MAX_SERVER_NAME_CHARS: usize = 48;
/// Longest message of the day, in characters.
pub const MAX_MOTD_CHARS: usize = 500;
/// Highest minimum security level a server can be raised to from a client (see
/// [`AdminAction::UpdateServer`]). Each level doubles the work an identity takes, and every
/// connection is checked against the minimum, so much past this nobody could connect again.
pub const MAX_MIN_SECURITY_LEVEL: u8 = 40;
/// Longest channel name, in characters.
pub const MAX_CHANNEL_NAME_CHARS: usize = 32;
/// Most channels a server can have.
pub const MAX_CHANNELS: usize = 100;
/// Longest channel topic, in characters.
pub const MAX_TOPIC_CHARS: usize = 300;
/// Longest category name, in characters.
pub const MAX_CATEGORY_NAME_CHARS: usize = 32;
/// Most categories a server can have.
pub const MAX_CATEGORIES: usize = 50;
/// While someone keeps typing, their client sends [`ClientMsg::Typing`] at most this often.
pub const TYPING_RESEND_MS: u64 = 5_000;
/// How long a [`ServerMsg::Typing`] shows "is typing…" unless another one renews it. Longer than
/// [`TYPING_RESEND_MS`] so the indicator doesn't flicker between them.
pub const TYPING_SHOWN_MS: u64 = 8_000;

pub type ChannelId = i64;
pub type CategoryId = i64;
pub type SessionId = u32;
pub use attachment::{Attachment, AttachmentId, AttachmentLimits, UploadTarget};
pub use dm::{Dm, DmRejectReason, SealedDm};
pub use emoji::{CustomEmoji, EmojiId};
pub use image::{ImageFormat, ImageHash, MAX_IMAGE_BYTES};
pub use mention::MassMention;
pub use perms::{
    CHANNEL_PERMISSIONS, EVERYONE_NAME, EVERYONE_ROLE, Hierarchy, MAX_ROLE_NAME_CHARS, MAX_ROLES, Overwrite,
    PERMISSIONS, PermissionInfo, Permissions, Role, RoleColor, RoleId, channel_permissions, effective_permissions,
};
pub use pins::{MAX_PINS, PINS_SINCE, Pin};
pub use profile::{KnownUser, ProfileLink, UserProfile};
pub use reaction::Reaction;
pub use reads::{ChannelRead, READS_SINCE};
pub use reply::{Original, Reply};
pub use role_color::NameColor;
pub use role_icon::RoleIcon;
pub use scheduled::{ScheduleFailure, ScheduledId, ScheduledText};
pub use search::{SEARCH_SINCE, SearchQuery};
pub use slow_mode::{MAX_SLOW_MODE_SECS, TextLimit};
pub use sound::{Sound, SoundId};

pub type MessageId = i64;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelKind {
    Text,
    Voice,
}

/// Opus tuning for a voice channel. Nobody picks it: it follows from the bitrate
/// ([`Self::for_bitrate`]). It stays on the wire and in the database so older peers still read it.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VoiceCodec {
    /// Mono, tuned for speech (Opus `VOIP` application).
    #[default]
    OpusVoice,
    /// Full band stereo, for music and streams (Opus `AUDIO` application).
    OpusMusic,
}

impl VoiceCodec {
    /// Lowest bitrate coded as Opus Music. Below it, mono speech tuning sounds better and stereo
    /// would leave too few bits per side; from it up, speech sounds the same either way, so
    /// channels get stereo and the full range for free.
    pub const MUSIC_FROM: u32 = 96_000;

    pub fn for_bitrate(bitrate: u32) -> Self {
        if bitrate >= Self::MUSIC_FROM { Self::OpusMusic } else { Self::OpusVoice }
    }

    /// Channels encoded: 1 for Opus Voice, 2 for Opus Music. Receivers don't need this, since
    /// every Opus packet says how many channels it carries.
    pub fn channels(self) -> usize {
        match self {
            Self::OpusVoice => 1,
            Self::OpusMusic => 2,
        }
    }
}

/// Audio settings for a voice channel. Everyone in the channel encodes with these.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceSettings {
    /// Always [`VoiceCodec::for_bitrate`] once [`Self::clamped`]; whatever a peer sent is ignored.
    pub codec: VoiceCodec,
    /// Target bitrate in bits per second, within [`Self::MIN_BITRATE`]..=[`Self::MAX_BITRATE`].
    pub bitrate: u32,
}

impl VoiceSettings {
    pub const MIN_BITRATE: u32 = 8_000;
    /// Opus's own limit.
    pub const MAX_BITRATE: u32 = 510_000;
    pub const DEFAULT_BITRATE: u32 = 64_000;
    /// Highest bitrate sent in 20 ms frames. Above it frames are 10 ms, so a packet stays under
    /// [`voice::MAX_OPUS_PAYLOAD`] (384 kbps × 20 ms is 960 bytes; 510 kbps × 10 ms is 638).
    pub const MAX_20MS_BITRATE: u32 = 384_000;

    /// The bitrate presets a channel editor offers, in kbps, ascending.
    pub const BITRATE_CHOICES: [u32; 9] = [16, 32, 64, 96, 128, 192, 256, 384, 510];

    /// Settings for `bitrate`, clamped, with the codec that goes with it.
    pub fn new(bitrate: u32) -> Self {
        Self { codec: VoiceCodec::OpusVoice, bitrate }.clamped()
    }

    /// What the bitrate does, for channel editors.
    pub fn bitrate_hint() -> String {
        format!(
            "Below {} kbps, voice is mono and tuned for speech (64 is plenty for talking). From {} up, \
             it's full-range stereo for music and streams. Higher uses more bandwidth for everyone in the channel.",
            VoiceCodec::MUSIC_FROM / 1000,
            VoiceCodec::MUSIC_FROM / 1000
        )
    }

    pub fn clamped(self) -> Self {
        let bitrate = self.bitrate.clamp(Self::MIN_BITRATE, Self::MAX_BITRATE);
        Self { codec: VoiceCodec::for_bitrate(bitrate), bitrate }
    }

    /// Opus frame length the sender uses, in milliseconds: 20, or 10 above
    /// [`Self::MAX_20MS_BITRATE`].
    pub fn frame_ms(self) -> u32 {
        if self.clamped().bitrate > Self::MAX_20MS_BITRATE { 10 } else { 20 }
    }
}

impl Default for VoiceSettings {
    fn default() -> Self {
        Self { codec: VoiceCodec::OpusVoice, bitrate: Self::DEFAULT_BITRATE }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Channel {
    pub id: ChannelId,
    pub name: String,
    pub kind: ChannelKind,
    pub position: i32,
    /// Audio settings. Only meaningful for voice channels.
    pub voice: VoiceSettings,
    /// One line shown in the channel header. May be empty.
    pub topic: String,
    /// The category it's listed under. `None` sits above every category. `position` orders
    /// channels within their category.
    pub category: Option<CategoryId>,
    /// Seconds each identity must wait between messages (see [`slow_mode`]). `0` is off. Always `0`
    /// for voice channels before [`VOICE_CHAT_SINCE`].
    pub slow_mode_secs: u32,
    /// Per-role permission overrides, at most one per role (see [`perms`]). Servers only send a
    /// channel to people who can see it. Since [`perms::CHANNEL_PERMISSIONS_SINCE`].
    #[serde(default)]
    pub overwrites: Vec<Overwrite>,
}

impl Channel {
    /// What someone holding `member_roles` may do here (see [`perms::channel_permissions`]).
    pub fn permissions(&self, roles: &[Role], member_roles: &[RoleId]) -> Permissions {
        perms::channel_permissions(roles, member_roles, &self.overwrites)
    }

    /// The override for `role`, if it has one.
    pub fn overwrite(&self, role: RoleId) -> Option<Overwrite> {
        self.overwrites.iter().find(|o| o.role == role).copied()
    }
}

/// A named group of channels in the sidebar. Text and voice channels mix freely inside one.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Category {
    pub id: CategoryId,
    pub name: String,
    pub position: i32,
}

/// Mute and deafen flags others can see, like the icons next to someone in Discord.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VoiceState {
    /// Muted their own microphone.
    pub self_mute: bool,
    /// Turned off their own speakers (implies muted).
    pub self_deaf: bool,
    /// Muted by a server admin. The server drops their voice.
    pub server_mute: bool,
    /// Deafened by a server admin. The server stops sending them voice.
    pub server_deaf: bool,
}

impl VoiceState {
    /// True when the server should not forward this user's voice.
    pub fn silenced(self) -> bool {
        self.self_mute || self.self_deaf || self.server_mute || self.server_deaf
    }

    /// True when the server should not send this user anyone's voice.
    pub fn deafened(self) -> bool {
        self.self_deaf || self.server_deaf
    }
}

/// The status someone picks. The default, and what a newcomer starts with, is `Online`.
///
/// Others see it through [`UserInfo::shown_presence`]. An identity that picked `Invisible` looks
/// offline to everyone else: the server leaves its sessions out of their user lists, and announces
/// them leaving when it goes invisible. The one exception is a session in a voice channel, which
/// everyone in the server can see, because people in a call should know who can hear them.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum Presence {
    /// Picked by hand. Someone `Online` whose devices have all gone idle also shows as `Away`.
    Away,
    /// Your own client stays quiet: no mention sound or window flash. Others see the status.
    DoNotDisturb,
    /// Look offline to everyone else while staying connected.
    Invisible,
    /// Also what a status from a newer peer that this build doesn't know reads as (so it stays
    /// last: serde wants its catch-all there).
    #[default]
    #[serde(other)]
    Online,
}

impl Presence {
    pub const ALL: [Self; 4] = [Self::Online, Self::Away, Self::DoNotDisturb, Self::Invisible];

    pub fn label(self) -> &'static str {
        match self {
            Self::Online => "Online",
            Self::Away => "Away",
            Self::DoNotDisturb => "Do Not Disturb",
            Self::Invisible => "Invisible",
        }
    }

    /// A stable name for storage and logs.
    pub fn key(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Away => "away",
            Self::DoNotDisturb => "dnd",
            Self::Invisible => "invisible",
        }
    }

    /// The inverse of [`Presence::key`]. Unknown names are `None`.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.key() == key)
    }
}

/// A device with no keyboard or mouse input for this long reports itself idle with
/// [`ClientMsg::SetIdle`].
pub const IDLE_AFTER_SECS: u64 = 10 * 60;

/// One connected session, as other users see it.
///
/// An identity can be connected from several devices at once (and over IRC), each with its own
/// session. The server keeps what belongs to the identity (nickname, avatar, profile, roles,
/// server mute and deafen, presence and idleness) the same on all of them; the rest (`voice_channel`, self mute and
/// deafen, `security_level`) is per device. Only one session per identity is ever in voice.
/// Clients show one row per person; see [`people`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct UserInfo {
    pub session: SessionId,
    /// Stable identity UID (see `fireside-identity`).
    pub uid: String,
    pub nickname: String,
    /// Profile picture. Fetch the bytes with [`ClientMsg::FetchImage`].
    pub avatar: Option<ImageHash>,
    /// Roles they hold, not counting `@everyone` (see [`perms`]). Order means nothing.
    pub roles: Vec<RoleId>,
    /// Unix seconds of their first ever connection to this server.
    pub first_seen: i64,
    pub voice_channel: Option<ChannelId>,
    pub voice: VoiceState,
    /// Identity security level (see `fireside-identity`), worked out by the server.
    pub security_level: u8,
    /// Bio, links and banner colour.
    pub profile: UserProfile,
    /// ed25519 identity key. Clients encrypt direct messages to it, after checking it hashes to
    /// `uid` (never take a server's word for a key).
    #[serde(with = "serde_bytes")]
    pub public_key: [u8; 32],
    /// The status they picked (see [`Presence`]). Belongs to the identity, so it's the same on
    /// every one of its sessions, and the server remembers it between connections. Show
    /// [`UserInfo::shown_presence`] rather than this.
    #[serde(default)]
    pub presence: Presence,
    /// Every one of the identity's sessions has gone idle (see [`ClientMsg::SetIdle`]). Same on
    /// all of them.
    #[serde(default)]
    pub idle: bool,
    /// The [sound](sound) clients play instead of the join chime when this person joins a voice
    /// channel, if the server still has it. Belongs to the identity, like `presence`.
    #[serde(default)]
    pub entry_sound: Option<SoundId>,
}

impl UserInfo {
    /// What to show next to them: their chosen [`Presence`], except that someone online whose
    /// devices have all gone idle shows as away.
    pub fn shown_presence(&self) -> Presence {
        match self.presence {
            Presence::Online if self.idle => Presence::Away,
            p => p,
        }
    }

    /// Their effective permissions, given the server's roles.
    pub fn permissions(&self, roles: &[Role]) -> Permissions {
        effective_permissions(roles, &self.roles)
    }

    pub fn hierarchy(&self, roles: &[Role]) -> Hierarchy {
        Hierarchy::of(roles, &self.roles)
    }

    /// What they may do in `channel`, given the server's roles.
    pub fn channel_permissions(&self, roles: &[Role], channel: &Channel) -> Permissions {
        channel.permissions(roles, &self.roles)
    }
}

/// One entry per identity, for a member list: the session in a voice channel if there is one,
/// otherwise `prefer` if it's that identity's (pass your own session so you see your own device's
/// info), otherwise the identity's first session in `users`. People come out in the order their
/// first session appears.
pub fn people<'a>(users: impl IntoIterator<Item = &'a UserInfo>, prefer: Option<SessionId>) -> Vec<&'a UserInfo> {
    let mut out: Vec<&UserInfo> = Vec::new();
    // Where each identity is in `out`. Clients ask every time they draw, and with thousands of
    // people online, looking through `out` for each one would cost millions of comparisons.
    let mut at: HashMap<&str, usize> = HashMap::new();
    for user in users {
        match at.entry(&user.uid) {
            Entry::Vacant(new) => {
                new.insert(out.len());
                out.push(user);
            }
            Entry::Occupied(at) => {
                let pick = &mut out[*at.get()];
                let rank = |u: &UserInfo| (u.voice_channel.is_some(), Some(u.session) == prefer);
                if rank(user) > rank(pick) {
                    *pick = user;
                }
            }
        }
    }
    out
}

/// Privilege key group name that grants the built-in administrator role. Servers also accept a
/// role's name (case-insensitive) as the group.
pub const ADMIN_GROUP: &str = "admin";

/// Most members [`ServerMsg::Members`] lists.
pub const MAX_MEMBERS_LISTED: usize = 2000;

/// Someone who has connected at least once, online or not. See [`ClientMsg::FetchMembers`].
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub uid: String,
    /// The nickname they last used.
    pub nickname: String,
    pub avatar: Option<ImageHash>,
    /// Roles they hold, not counting `@everyone`.
    pub roles: Vec<RoleId>,
    /// Unix seconds of their first ever connection to this server.
    pub first_seen: i64,
    /// Unix seconds they were last connected (or connected at, if online now).
    pub last_seen: i64,
    pub banned: bool,
    /// Identity security level (proof-of-work strength) as of their latest connection.
    pub security_level: u8,
    /// How they first joined. [`JoinMethod::Unknown`] unless you have `ASSIGN_ROLES`.
    pub joined_via: JoinMethod,
}

/// How a member first joined the server.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub enum JoinMethod {
    /// They joined before the server recorded this.
    #[default]
    Unknown,
    /// An invite link with no privilege key.
    Invite,
    /// An invite carrying a privilege key, redeemed on that first connection.
    PrivilegeKey {
        /// The key's first [`JOIN_KEY_PREFIX`] characters, enough to tell keys apart without
        /// revealing a whole one.
        key: String,
        /// The group the key named, e.g. `"admin"`.
        group: String,
    },
}

/// How much of a privilege key [`JoinMethod::PrivilegeKey`] shows.
pub const JOIN_KEY_PREFIX: usize = 8;
/// Bounds for [`AdminAction::PruneMembers`]'s `days`.
pub const MIN_PRUNE_DAYS: u32 = 1;
pub const MAX_PRUNE_DAYS: u32 = 365;

impl Member {
    pub fn hierarchy(&self, roles: &[Role]) -> Hierarchy {
        Hierarchy::of(roles, &self.roles)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct TextMessage {
    pub id: MessageId,
    pub channel: ChannelId,
    pub author_uid: String,
    pub author_nickname: String,
    pub body: String,
    /// Unix seconds.
    pub sent_at: i64,
    /// Identities this message pings, each one named in `body` (see [`mention`]). The sender
    /// chooses them; the server drops any whose nickname the body doesn't mention.
    pub pings: Vec<String>,
    /// `@everyone` or `@here`, if the body has one and the author has `MENTION_EVERYONE`.
    pub mass: Option<MassMention>,
    /// Roles this message pings with `@Role`: each named in `body` and either mentionable or
    /// pinged by someone with `MENTION_EVERYONE`. Never `@everyone`.
    pub role_pings: Vec<RoleId>,
    /// The message this one answers, with a preview of it (see [`reply`]).
    pub reply: Option<Reply>,
    /// When the author last edited it (Unix seconds), if they have.
    pub edited_at: Option<i64>,
    /// Who pinned it to its channel and when, while it's pinned (see [`pins`]).
    pub pinned: Option<Pin>,
    /// Reactions, in the order each emoji was first used (see [`reaction`]). Empty in
    /// [`ServerMsg::MessageEdited`], [`ServerMsg::PinChanged`] and [`ServerMsg::Pins`]: editing or
    /// pinning leaves them as they were, so keep the ones you have.
    #[serde(default)]
    pub reactions: Vec<Reaction>,
    /// Files on it (see [`attachment`]), at most [`attachment::MAX_PER_MESSAGE`]. `body` may be
    /// empty when there are any. Clients before [`attachment::SINCE`] get their names in `body`.
    #[serde(default)]
    pub attachments: Vec<Attachment>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    pub name: String,
    pub motd: String,
    /// Minimum identity security level this server accepts.
    pub min_security_level: u8,
    /// Server icon. Fetch the bytes with [`ClientMsg::FetchImage`].
    pub icon: Option<ImageHash>,
    /// The server's own emoji, by name.
    pub emoji: Vec<CustomEmoji>,
    /// The server stores and forwards end-to-end encrypted direct messages.
    pub direct_messages: bool,
    /// The soundboard (see [`sound`]). Empty from servers before [`sound::SOUNDBOARD_SINCE`].
    #[serde(default)]
    pub sounds: Vec<Sound>,
    /// What files it takes, or `None` if it doesn't take any (or is from before
    /// [`attachment::SINCE`]).
    #[serde(default)]
    pub attachments: Option<AttachmentLimits>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum ClientMsg {
    /// First message on the control stream.
    Hello {
        /// The client's [`PROTOCOL_VERSION`].
        version: u32,
        #[serde(with = "serde_bytes")]
        public_key: [u8; 32],
        /// Proof-of-work counter for the security level.
        counter: u64,
        nickname: String,
        /// Profile picture. If the server doesn't have it, it answers with
        /// [`ServerMsg::NeedImage`] after the welcome.
        avatar: Option<ImageHash>,
        /// ed25519 signature over the TLS exported keying material. 64 bytes.
        #[serde(with = "serde_bytes")]
        signature: Vec<u8>,
        /// One-time privilege key (like a TeamSpeak token) that grants a server group.
        privilege_key: Option<String>,
        /// Bio, links and banner colour. A server that refuses it (see
        /// [`profile::clean_profile`]) connects you with an empty one and says why.
        profile: UserProfile,
        /// The code a sign-in in the browser ended with (see [`sign_in`]).
        #[serde(default)]
        sign_in: Option<sign_in::Code>,
    },
    /// Join a voice channel. Any other session of your identity that's in voice is taken out of
    /// it first (and told with [`ServerMsg::VoiceMovedElsewhere`]).
    JoinVoice {
        channel: ChannelId,
    },
    LeaveVoice,
    SendText {
        channel: ChannelId,
        body: String,
        /// Who it pings, by UID (see [`TextMessage::pings`]). At most [`MAX_PINGS`]; the rest
        /// are ignored.
        pings: Vec<String>,
        /// Roles it pings (see [`TextMessage::role_pings`]). At most [`MAX_PINGS`].
        role_pings: Vec<RoleId>,
        /// Answers this message in the same channel (see [`reply`]). One that doesn't exist there
        /// (any more) is ignored. Its author may be in `pings` without being named in `body`:
        /// that's how a reply pings the person it answers.
        reply_to: Option<MessageId>,
        /// Files you've uploaded for this channel, in the order to show them. The message is
        /// refused if any isn't there. `body` may be empty with these.
        #[serde(default)]
        attachments: Vec<AttachmentId>,
    },
    /// Ask for everyone who has connected before, online or not: for the member list's offline
    /// section, and to manage their roles. Answered with [`ServerMsg::Members`]. Open to everyone
    /// from [`MEMBER_LIST_VERSION`]; older servers need `ASSIGN_ROLES`.
    FetchMembers,
    /// Ask for the most recent messages in a text channel. Answered with [`ServerMsg::History`].
    FetchHistory {
        channel: ChannelId,
    },
    /// Change nickname, profile picture and profile details. If the server lacks the image it
    /// replies with [`ServerMsg::NeedImage`] and applies the change once
    /// [`ClientMsg::UploadImage`] arrives.
    SetProfile {
        nickname: String,
        avatar: Option<ImageHash>,
        profile: UserProfile,
    },
    /// Image bytes the server asked for with [`ServerMsg::NeedImage`]. Unrequested uploads are
    /// ignored. At most [`MAX_IMAGE_BYTES`], PNG, JPEG, WebP or GIF.
    UploadImage {
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    /// Ask for an avatar or server icon by hash.
    FetchImage {
        hash: ImageHash,
    },
    SetVoiceState {
        self_mute: bool,
        self_deaf: bool,
    },
    /// Each action needs its own permission; see [`AdminAction`]. Refused with
    /// [`ServerMsg::Error`].
    Admin(AdminAction),
    /// Ask what the server remembers about an identity, e.g. the author of an old message.
    /// Answered with [`ServerMsg::KnownUser`] or [`ServerMsg::UserUnknown`].
    FetchUser {
        uid: String,
    },
    /// Start a video stream (screen share or camera) in your voice channel, or change the size
    /// and frame rate of one already running. Answered with [`ServerMsg::VideoAccepted`] (or
    /// [`ServerMsg::VideoStopped`]); then send frames as described in [`video`].
    StartVideo {
        stream: video::StreamId,
        request: video::ShareRequest,
    },
    StopVideo {
        stream: video::StreamId,
    },
    /// Start receiving one of someone's streams. They must be sending it in your voice channel.
    WatchVideo {
        session: SessionId,
        stream: video::StreamId,
        /// Send its sound too, if it has any (see [`stream_sound`]).
        #[serde(default)]
        sound: bool,
        /// You can play AV1 (see [`video`]). Ask again to change this or `sound`.
        #[serde(default)]
        av1: bool,
    },
    UnwatchVideo {
        session: SessionId,
        stream: video::StreamId,
    },
    /// You're watching this stream and can't decode until the next keyframe (you just started
    /// watching, or frames went missing). The server passes it on, rate-limited.
    RequestKeyframe {
        session: SessionId,
        stream: video::StreamId,
    },
    /// An end-to-end encrypted direct message for `to` (a UID). The server stores it until the
    /// recipient acknowledges it, and answers with [`ServerMsg::DmStored`] or
    /// [`ServerMsg::DmRejected`].
    SendDm {
        to: String,
        sealed: SealedDm,
        /// The encrypted files it comes with, and their previews, already uploaded here for `to`. At
        /// most [`attachment::MAX_PER_MESSAGE`] of each; before [`attachment::PREVIEWS_SINCE`],
        /// that many together. Refused with
        /// [`DmRejectReason::FilesMissing`] if any isn't there. The recipient finds the same ids
        /// inside the message.
        #[serde(default)]
        attachments: Vec<AttachmentId>,
    },
    /// The recipient has safely stored these DMs (by [`Dm::id`]); the server deletes them. At
    /// most [`dm::MAX_DM_ACKS`] ids.
    AckDms {
        ids: Vec<i64>,
    },
    /// You're typing in a text channel. Send it as typing starts, then at most every
    /// [`TYPING_RESEND_MS`] while it goes on. Everyone else gets [`ServerMsg::Typing`].
    Typing {
        channel: ChannelId,
    },
    /// Delete a message. Your own always; anyone else's needs `DELETE_MESSAGES`. Answered with
    /// a broadcast [`ServerMsg::MessageDeleted`].
    DeleteMessage {
        channel: ChannelId,
        message: MessageId,
    },
    /// WebTransport only: the first message, asking for the nonce that `Hello` signs. See
    /// [`web_auth_material`].
    Challenge,
    /// Ask for the messages just before `before` in a text channel, to scroll further back.
    /// Answered with [`ServerMsg::HistoryBefore`].
    FetchHistoryBefore {
        channel: ChannelId,
        before: MessageId,
    },
    /// Post this in `channel` at `send_at` (Unix seconds) instead of now; see [`scheduled`].
    /// Checked like [`ClientMsg::SendText`] (slow mode aside, which applies when it's posted),
    /// plus the time and [`scheduled::MAX_SCHEDULED`]. Answered with
    /// [`ServerMsg::ScheduledTexts`] to every session of your identity, or [`ServerMsg::Error`].
    ScheduleText {
        channel: ChannelId,
        body: String,
        pings: Vec<String>,
        role_pings: Vec<RoleId>,
        send_at: i64,
    },
    /// Drop one of your scheduled messages, failed or not. Answered with
    /// [`ServerMsg::ScheduledTexts`].
    CancelScheduled {
        id: ScheduledId,
    },
    /// Replace the text of one of your own messages (nobody can edit anyone else's). Needs
    /// `SEND_MESSAGES`, and counts towards the flood limit but not slow mode. Pings are checked
    /// as for [`ClientMsg::SendText`], but nobody is notified again. Answered with a broadcast
    /// [`ServerMsg::MessageEdited`]; an unchanged body is ignored.
    EditMessage {
        channel: ChannelId,
        message: MessageId,
        body: String,
        pings: Vec<String>,
        role_pings: Vec<RoleId>,
    },
    /// Pick your status, for every session of your identity. The server remembers it for your
    /// next connection; everyone who can see you gets [`ServerMsg::UserUpdated`] (or, going
    /// invisible or coming back, [`ServerMsg::UserLeft`] and [`ServerMsg::UserJoined`]).
    SetPresence {
        presence: Presence,
    },
    /// This device has had no input for [`IDLE_AFTER_SECS`] (`true`), or has again (`false`).
    /// Every session starts out active. When all of an identity's sessions are idle, its
    /// [`UserInfo::idle`] is set.
    SetIdle {
        idle: bool,
    },
    /// Pin a message to its channel (`pinned: true`) or unpin it. Needs `PIN_MESSAGES`, and a
    /// channel holds at most [`MAX_PINS`]. Answered with a broadcast [`ServerMsg::PinChanged`];
    /// pinning what's already pinned, or unpinning what isn't, changes nothing. See [`pins`].
    SetPinned {
        channel: ChannelId,
        message: MessageId,
        pinned: bool,
    },
    /// Ask for a text channel's pinned messages. Answered with [`ServerMsg::Pins`].
    FetchPins {
        channel: ChannelId,
    },
    /// Play one of the server's [sounds](sound) to everyone in your voice channel, yourself
    /// included, with [`ServerMsg::SoundPlayed`]. Needs `SPEAK`, and not being server muted or
    /// deafened; at most one every [`sound::PLAY_COOLDOWN_MS`].
    PlaySound {
        sound: SoundId,
    },
    /// Pick the sound played instead of the join chime when you join a voice channel, or `None`
    /// for the chime. Kept for your identity, so it follows you across devices; everyone sees it
    /// in your [`UserInfo::entry_sound`].
    SetEntrySound {
        sound: Option<SoundId>,
    },
    /// Ask for a sound's clip by hash. Answered with [`ServerMsg::SoundClip`].
    FetchSound {
        hash: ImageHash,
    },
    /// Add your reaction to a message (`add`), or take it back (see [`reaction`]). `emoji` is a
    /// standard emoji or a [token](emoji::token) for one of the server's own. Anyone who can see
    /// the channel may join a reaction the message has; an emoji it doesn't have needs
    /// `ADD_REACTIONS` in the channel (before [`reaction::JOIN_SINCE`], joining did too), and is
    /// refused once the message has [`reaction::MAX_KINDS`] others. Answered with a broadcast
    /// [`ServerMsg::Reacted`] if it changed anything.
    React {
        channel: ChannelId,
        message: MessageId,
        emoji: String,
        add: bool,
    },
    /// Search the messages of the text channels you can see (see [`search`]). Answered with
    /// [`ServerMsg::SearchResults`] or [`ServerMsg::SearchFailed`], carrying the same `id`. For
    /// the next page, ask again with `before` as the last page's [`ServerMsg::SearchResults`]
    /// `next`. Since [`SEARCH_SINCE`].
    SearchMessages {
        /// Any number, to tell which answer goes with which search.
        id: u32,
        query: SearchQuery,
        /// Only messages with a lower id than this.
        #[serde(default)]
        before: Option<MessageId>,
    },
    /// Ask for the messages on either side of one in a text channel, to open it wherever it is in
    /// the history. Answered with [`ServerMsg::HistoryAround`]. Since [`SEARCH_SINCE`].
    FetchHistoryAround {
        channel: ChannelId,
        message: MessageId,
    },
    /// Start sending a file (see [`attachment`]). Answered with [`ServerMsg::UploadProgress`],
    /// saying it's all there already if you uploaded this one before, or
    /// [`ServerMsg::UploadRefused`].
    StartUpload {
        id: AttachmentId,
        target: UploadTarget,
        /// Empty for a direct message, as is `media_type`: they're in the encrypted message.
        name: String,
        media_type: String,
        /// Bytes to come: of ciphertext, for a direct message.
        size: u64,
        /// It's the preview of this file, which you've uploaded for the same channel and no message
        /// has yet. It isn't named in the message, and each file has at most one. At most
        /// [`attachment::MAX_PREVIEW_BYTES`]. Never set for a direct message, where what it is isn't
        /// the server's to know. Since [`attachment::PREVIEWS_SINCE`]: an older server would take it
        /// for a file of its own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview_of: Option<AttachmentId>,
    },
    /// The next [`attachment::CHUNK`] bytes of an upload.
    UploadChunk {
        id: AttachmentId,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    /// Forget an upload, finished or not, that no message has claimed. Not answered.
    CancelUpload {
        id: AttachmentId,
    },
    /// Ask for the [`attachment::CHUNK`] of a file that starts at `offset`. Answered with
    /// [`ServerMsg::AttachmentChunk`] or [`ServerMsg::AttachmentUnavailable`].
    FetchAttachment {
        id: AttachmentId,
        offset: u64,
    },
    /// Ask what you have and haven't read (see [`reads`]). Answered with
    /// [`ServerMsg::ReadState`] for every text channel you can see. Since [`READS_SINCE`].
    FetchReadState,
    /// You've read each of these text channels up to that message. Positions only move forward,
    /// and channels you can't see are passed over. Answered with [`ServerMsg::ReadState`] for the
    /// rest, moved or not; your other devices get it for those that moved. Since [`READS_SINCE`].
    MarkRead {
        /// Up to [`MAX_CHANNELS`].
        channels: Vec<(ChannelId, MessageId)>,
    },
    /// Ask for the newest messages that mention you, in the text channels you can see. Answered
    /// with [`ServerMsg::Mentions`]. For the next page, ask again with `before` as that answer's
    /// `next`. Since [`READS_SINCE`].
    FetchMentions {
        /// Any number, to tell which answer goes with which request.
        #[serde(default)]
        id: u32,
        /// Only messages with a lower id than this.
        #[serde(default)]
        before: Option<MessageId>,
        /// Only those you haven't read.
        #[serde(default)]
        unread_only: bool,
    },
    /// Ask for the webhooks and apps in the channels you can see. Needs `MANAGE_WEBHOOKS`.
    /// Answered with [`ServerMsg::Integrations`]. Since [`integration::SINCE`].
    FetchIntegrations,
    /// Run an app's slash command in a channel. Needs `SEND_MESSAGES` there. Answered with
    /// [`ServerMsg::CommandDone`]; what the app says comes before it as a [`ServerMsg::Text`] for
    /// everyone. Since [`integration::SINCE`].
    RunCommand {
        /// Any number, to tell which answer goes with which command.
        id: u32,
        channel: ChannelId,
        app: integration::AppId,
        /// Its name, without the slash.
        command: String,
        /// What was typed after it, at most [`integration::MAX_ARGUMENTS`] bytes.
        arguments: String,
    },
    /// Ask for the ban list (see [`bans`]). Needs `BAN_MEMBERS`. Answered with
    /// [`ServerMsg::Bans`]; for the next page, ask again with `after` as that answer's `next`.
    /// Since [`bans::SINCE`].
    FetchBans {
        #[serde(default)]
        after: Option<String>,
    },
    /// Ask who's timed out (see [`timeouts`]). Needs `TIMEOUT_MEMBERS`. Answered with
    /// [`ServerMsg::Timeouts`]; for the next page, ask again with `after` as that answer's `next`.
    /// Since [`timeouts::SINCE`].
    FetchTimeouts {
        #[serde(default)]
        after: Option<String>,
    },
    /// Ask for the newest entries of the audit log (see [`audit`]), or with `before`, the newest
    /// older than the entry with that id. Needs `VIEW_AUDIT_LOG`. Answered with
    /// [`ServerMsg::AuditLog`]; for the next page, ask again with `before` as that answer's
    /// `next`. Since [`audit::SINCE`].
    FetchAuditLog {
        #[serde(default)]
        before: Option<i64>,
        #[serde(default)]
        filter: audit::AuditFilter,
    },
    /// Ask which messages are waiting for a moderator (see [`automod`]): your own, and with
    /// `DELETE_MESSAGES` everyone's in the channels you can see. Answered with
    /// [`ServerMsg::HeldMessages`]. Since [`automod::SINCE`], like the next two.
    FetchHeld,
    /// Send a held message to its channel (`approve`), or delete it. Needs `DELETE_MESSAGES` and
    /// seeing the channel. You can take back your own without. Answered to whoever could see it
    /// waiting with [`ServerMsg::HeldReviewed`].
    ReviewHeld {
        message: MessageId,
        approve: bool,
    },
    /// Ask for AutoMod's list of words. Needs `EDIT_SERVER`. Answered with
    /// [`ServerMsg::AutomodWords`].
    FetchAutomodWords,
    /// Ask to sign in with the server's provider (see [`sign_in`]). Answered with
    /// [`ServerMsg::SignInStarted`]. Since [`sign_in::SINCE`], like the next three.
    StartSignIn,
    /// The code the browser came back with. Answered with [`ServerMsg::SignIn`],
    /// [`ServerMsg::SignInFailed`] or [`ServerMsg::IdentityFound`].
    FinishSignIn(sign_in::Code),
    /// Take your account off this identity, with the roles it gave. Answered with
    /// [`ServerMsg::SignedOut`].
    SignOut,
    /// Keep this sealed copy of your identity (a `fireside_identity::backup::Backup`) for the
    /// account you're signed in with, in place of any older one. Answered with
    /// [`ServerMsg::SignIn`] to all your devices, with whichever is the newest, or with
    /// [`ServerMsg::BackupRefused`].
    StoreBackup {
        #[serde(with = "serde_bytes")]
        backup: Vec<u8>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum AdminAction {
    /// Server name, message of the day, icon and minimum security level. An icon the server
    /// doesn't have triggers [`ServerMsg::NeedImage`] first.
    ///
    /// Needs `EDIT_SERVER`. The minimum security level applies to everyone on every connection,
    /// so raising it is refused past [`MAX_MIN_SECURITY_LEVEL`], past your own identity's level,
    /// or past the level of anyone else who holds `ADMINISTRATOR`: it can't lock you or them out.
    /// Keeping or lowering it is always allowed.
    UpdateServer {
        name: String,
        motd: String,
        icon: Option<ImageHash>,
        min_security_level: u8,
    },
    /// Added at the end of `category`.
    ///
    /// Needs `CREATE_CHANNELS`.
    CreateChannel {
        name: String,
        kind: ChannelKind,
        category: Option<CategoryId>,
    },
    /// Needs `EDIT_CHANNELS` if the name, voice settings or slow mode change, `SET_TOPICS` if the
    /// topic changes.
    UpdateChannel {
        channel: ChannelId,
        name: String,
        voice: VoiceSettings,
        topic: String,
        /// Slow mode interval, clamped to [`MAX_SLOW_MODE_SECS`]. Ignored for voice channels before
        /// [`VOICE_CHAT_SINCE`].
        slow_mode_secs: u32,
    },
    /// Needs `DELETE_CHANNELS`.
    DeleteChannel {
        channel: ChannelId,
    },
    /// Server-side mute and deafen for someone else. Applies to every session of their identity.
    ///
    /// Needs `MUTE_MEMBERS` / `DEAFEN_MEMBERS` for whichever flag changes, and to outrank them.
    SetUserVoice {
        session: SessionId,
        server_mute: bool,
        server_deaf: bool,
    },
    /// Disconnect someone: every session of their identity. They can come back.
    ///
    /// Needs `KICK_MEMBERS` and to outrank them. Not the server's owner. The reason goes to them
    /// alone, cleaned with [`bans::clean_reason`].
    Kick {
        session: SessionId,
        reason: String,
    },
    /// Disconnect every session of someone's identity and refuse it from now on.
    ///
    /// The same as [`Self::BanMember`], for servers before [`bans::SINCE`].
    Ban {
        session: SessionId,
        reason: String,
    },
    /// Refuse someone's identity from now on, and disconnect every session of it. They needn't be
    /// connected, but must have been here before.
    ///
    /// Needs `BAN_MEMBERS` and to outrank them. Not the server's owner, nor the last person with
    /// `ADMINISTRATOR`. People with `BAN_MEMBERS` get [`ServerMsg::BanAdded`]. Since
    /// [`bans::SINCE`].
    BanMember {
        uid: String,
        reason: String,
    },
    /// Lift someone's ban: they may connect again, with the roles they had. Needs `BAN_MEMBERS`
    /// and to outrank them. People with `BAN_MEMBERS` get [`ServerMsg::BanLifted`]. Since
    /// [`bans::SINCE`].
    Unban {
        uid: String,
    },
    /// Let someone look but not take part for `secs` seconds from now, between
    /// [`timeouts::MIN_SECS`] and [`timeouts::MAX_SECS`]; see [`timeouts`]. Takes the place of the
    /// one they're in. They needn't be connected, but must have been here before.
    ///
    /// Needs `TIMEOUT_MEMBERS` and to outrank them. Not yourself, the server's owner, someone who's
    /// banned, or the last person with `ADMINISTRATOR` who isn't timed out. They get
    /// [`ServerMsg::TimedOut`], people with `TIMEOUT_MEMBERS` get [`ServerMsg::TimeoutSet`]. Since
    /// [`timeouts::SINCE`].
    TimeOut {
        uid: String,
        secs: u32,
        reason: String,
    },
    /// End someone's timeout early. Needs `TIMEOUT_MEMBERS` and to outrank them. People with
    /// `TIMEOUT_MEMBERS` get [`ServerMsg::TimeoutEnded`]. Since [`timeouts::SINCE`].
    LiftTimeout {
        uid: String,
    },
    /// Added after the last category.
    ///
    /// Needs `MANAGE_CATEGORIES`.
    CreateCategory {
        name: String,
    },
    /// Needs `MANAGE_CATEGORIES`.
    RenameCategory {
        category: CategoryId,
        name: String,
    },
    /// Its channels move above every category rather than being deleted.
    ///
    /// Needs `MANAGE_CATEGORIES`.
    DeleteCategory {
        category: CategoryId,
    },
    /// Puts a channel at `index` among the channels of `category` (clamped to the end).
    ///
    /// Needs `ARRANGE_CHANNELS`.
    MoveChannel {
        channel: ChannelId,
        category: Option<CategoryId>,
        index: u32,
    },
    /// Puts a category at `index` among the categories (clamped to the end).
    ///
    /// Needs `ARRANGE_CHANNELS`.
    MoveCategory {
        category: CategoryId,
        index: u32,
    },
    /// Added just above `@everyone`, below every other role. Needs `MANAGE_ROLES`, and
    /// `permissions` may only hold permissions you have.
    CreateRole {
        name: String,
        color: Option<RoleColor>,
        permissions: Permissions,
        hoist: bool,
        mentionable: bool,
    },
    /// Needs `MANAGE_ROLES` and to outrank the role. For `@everyone` only `permissions` is used.
    /// Permissions you lack can't be added (ones already on the role may stay). The server's owner
    /// needs none of that: they may edit every role and add any permission. Answered with
    /// [`ServerMsg::RoleUpdateDone`] from [`role_icon::SINCE`].
    UpdateRole {
        role: RoleId,
        name: String,
        color: Option<RoleColor>,
        permissions: Permissions,
        hoist: bool,
        mentionable: bool,
        /// `None` takes the icon away, except from clients before [`role_icon::SINCE`], which
        /// don't know of it: it stays as it is. A picture the server doesn't have triggers
        /// [`ServerMsg::NeedImage`] first.
        #[serde(default)]
        icon: Option<RoleIcon>,
        /// The second colour of a gradient that starts with `color`, which it needs. `None` makes it
        /// solid, except from clients before [`role_color::SINCE`], which don't know of it: it stays
        /// if they leave `color` as it is.
        #[serde(default)]
        color_end: Option<RoleColor>,
    },
    /// Take someone (any session of their identity) out of their voice channel. They stay
    /// connected and can join again.
    ///
    /// Needs `DISCONNECT_MEMBERS` and to outrank them.
    DisconnectVoice {
        session: SessionId,
    },
    /// Adds a custom emoji, or replaces the image of one with the same name (it keeps its id, so
    /// messages that have it show the new image). An image the server doesn't have triggers
    /// [`ServerMsg::NeedImage`] first. See [`emoji`] for the limits.
    AddEmoji {
        name: String,
        image: ImageHash,
    },
    DeleteEmoji {
        name: String,
    },
    /// Refused if `to` is taken. Messages that have it keep it (they carry its id).
    RenameEmoji {
        from: String,
        to: String,
    },
    /// Needs `MANAGE_ROLES` and to outrank the role. Not `@everyone`.
    DeleteRole {
        role: RoleId,
    },
    /// Gives the role `position` (1 = just above `@everyone`), shifting others to keep positions
    /// unique and contiguous. Needs `MANAGE_ROLES`, and both the role's current position and
    /// `position` must be strictly below your highest role (no exception for administrators, so
    /// one can't lift a role above a fellow administrator). Not `@everyone`.
    MoveRole {
        role: RoleId,
        position: i32,
    },
    /// Give or take a role from any member who has connected before, online or not (see
    /// [`ClientMsg::FetchMembers`]). Needs `ASSIGN_ROLES` and to outrank the role, and you must
    /// outrank the member too, except that you may change your own roles below your top one.
    /// Answered with a broadcast [`ServerMsg::MemberUpdated`] (plus [`ServerMsg::UserUpdated`] if
    /// they're online).
    SetMemberRole {
        uid: String,
        role: RoleId,
        granted: bool,
    },
    /// Remove members not seen for at least `days` (clamped to [`MIN_PRUNE_DAYS`]..=
    /// [`MAX_PRUNE_DAYS`]): their record and roles go, as if they'd never joined, and they can
    /// come back as newcomers. Needs `PRUNE_MEMBERS`. Only members who are offline, not banned
    /// (their record is what keeps them banned), not you, and ranked strictly below you; without
    /// `include_roles`, only those holding no roles at all. Never leaves the server without an
    /// administrator. Their messages stay.
    ///
    /// Answered with [`ServerMsg::PruneResult`]. With `dry_run` nothing changes and the count is
    /// who *would* go; otherwise a [`ServerMsg::MembersRemoved`] broadcast follows.
    PruneMembers {
        days: u32,
        include_roles: bool,
        dry_run: bool,
    },
    /// Sets the `change` bits of `role`'s override in `channel` (see [`perms::Overwrite`]) from
    /// `allow` and `deny`, keeping the rest as stored, so quick edits made before the last one is
    /// confirmed don't undo it. An override left empty is removed. Only
    /// [`perms::CHANNEL_PERMISSIONS`] bits are kept.
    ///
    /// Needs `EDIT_CHANNELS` and to outrank the role, and you may only allow or deny permissions
    /// you have in that channel. Refused if it would hide the channel from you. Answered with
    /// [`ServerMsg::ChannelsUpdated`].
    SetChannelOverwrite {
        channel: ChannelId,
        role: RoleId,
        change: Permissions,
        allow: Permissions,
        deny: Permissions,
    },
    /// Check GitHub Releases for a newer server, and with `install`, install it and restart.
    /// Answered with [`ServerMsg::ServerUpdate`]. Needs `ADMINISTRATOR`.
    ServerUpdate {
        install: bool,
    },
    /// Adds a sound to the soundboard: a clip as described in [`sound`]. Needs `MANAGE_SOUNDBOARD`
    /// (before [`perms::MANAGE_SOUNDBOARD_SINCE`], `MANAGE_EMOJI`).
    AddSound {
        name: String,
        #[serde(with = "serde_bytes")]
        clip: Vec<u8>,
    },
    /// Needs what [`Self::AddSound`] does.
    RenameSound {
        sound: SoundId,
        name: String,
    },
    /// Needs what [`Self::AddSound`] does. Anyone who had it as their entry sound gets the join
    /// chime again.
    DeleteSound {
        sound: SoundId,
    },
    /// Makes `uid` the server's owner instead of you (see [`perms`]). Only the owner may, whatever
    /// anyone's roles. `uid` must have connected before and not be banned. Answered with a
    /// broadcast [`ServerMsg::ServerOwner`]. Since [`perms::OWNER_SINCE`].
    TransferOwnership {
        uid: String,
    },
    /// Set up webhooks and apps. Needs `MANAGE_WEBHOOKS`. Since [`integration::SINCE`].
    Integration {
        /// Any number, to tell which answer goes with which change.
        id: u32,
        action: integration::IntegrationAction,
    },
    /// Take words off AutoMod's list, then put others on it (see [`automod::clean_word`]). Needs
    /// `EDIT_SERVER`. Everyone with that gets the list as it is then
    /// ([`ServerMsg::AutomodWords`]). Since [`automod::SINCE`].
    ChangeAutomodWords {
        #[serde(default)]
        add: Vec<String>,
        #[serde(default)]
        remove: Vec<String>,
    },
}

/// Where the server stands with updating itself (see [`AdminAction::ServerUpdate`]).
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum ServerUpdateState {
    /// `current` is the newest release.
    UpToDate {
        current: String,
    },
    /// A newer release is out.
    Available {
        current: String,
        latest: String,
    },
    /// Downloading and installing `version`.
    Installing {
        version: String,
    },
    /// Installed `version`; the server is restarting, which disconnects everyone briefly.
    Restarting {
        version: String,
    },
    Failed {
        message: String,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum RejectReason {
    VersionMismatch {
        server: u32,
    },
    BadSignature,
    SecurityLevelTooLow {
        required: u8,
        have: u8,
    },
    InvalidNickname,
    Banned {
        reason: String,
    },
    ServerFull,
    /// You have to sign in first (see [`sign_in`]), at `url`. Only for clients from
    /// [`sign_in::SINCE`]; older ones get [`Self::VersionMismatch`].
    SignInRequired {
        provider: String,
        url: String,
    },
    /// Signing in worked, and the account has other identities here: pick who to be, and hand the
    /// code in again (see [`sign_in`]). Only for clients that handed one in.
    IdentityFound {
        provider: String,
        found: Vec<sign_in::Found>,
    },
    /// You have to sign in, and the account you did that with is that of an identity that's timed out
    /// for this long, which a new one isn't a way around. Only for clients from [`timeouts::SINCE`];
    /// older ones get [`Self::Banned`] with this in words.
    AccountTimedOut {
        left_secs: u32,
    },
}

impl std::fmt::Display for RejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VersionMismatch { server } => write!(
                f,
                "this client is too old for the server (server speaks v{server}, client speaks \
                 v{PROTOCOL_VERSION}); update Fireside"
            ),
            Self::BadSignature => f.write_str("identity signature check failed"),
            Self::SecurityLevelTooLow { required, have } => {
                write!(f, "security level {have} is below the server's minimum of {required}")
            }
            Self::InvalidNickname => f.write_str("nickname is empty or too long"),
            Self::Banned { reason } if reason.is_empty() => f.write_str("banned"),
            Self::Banned { reason } => write!(f, "banned: {reason}"),
            Self::ServerFull => f.write_str("server is full"),
            // Not the link, which is good for a sign-in: this goes in logs.
            Self::SignInRequired { provider, .. } => write!(f, "you need to sign in with {provider}"),
            Self::IdentityFound { provider, .. } => write!(f, "your {provider} account has another identity here"),
            Self::AccountTimedOut { left_secs } => f.write_str(&timeouts::account_refusal(*left_secs)),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum ServerMsg {
    Welcome {
        /// The server's [`PROTOCOL_VERSION`]. Clients offer only what it supports.
        version: u32,
        session: SessionId,
        server: ServerInfo,
        /// Every role on the server, `@everyone` included. Your own are in your entry in `users`.
        roles: Vec<Role>,
        /// The channels you can see.
        channels: Vec<Channel>,
        users: Vec<UserInfo>,
        categories: Vec<Category>,
    },
    Rejected(RejectReason),
    UserJoined(UserInfo),
    UserLeft {
        session: SessionId,
    },
    /// Anything about a connected user changed: nickname, avatar, voice channel, mute state.
    UserUpdated(UserInfo),
    Text(TextMessage),
    History {
        channel: ChannelId,
        messages: Vec<TextMessage>,
    },
    /// The server wants these image bytes; answer with [`ClientMsg::UploadImage`].
    NeedImage {
        hash: ImageHash,
    },
    /// Answer to [`ClientMsg::FetchImage`].
    Image {
        hash: ImageHash,
        #[serde(with = "serde_bytes")]
        bytes: Vec<u8>,
    },
    /// Answer to [`ClientMsg::FetchImage`] for an image the server doesn't have.
    ImageUnavailable {
        hash: ImageHash,
    },
    ServerUpdated(ServerInfo),
    /// The channels you can see, after any channel was created, changed or deleted, or what you
    /// can see changed (roles or overrides).
    ChannelsUpdated(Vec<Channel>),
    /// You were removed by an admin. The connection closes right after. `reason` may be empty
    /// (see [`bans::given`]).
    Kicked {
        reason: String,
        banned: bool,
    },
    /// A request failed; the connection stays up.
    Error {
        message: String,
    },
    /// The full category list, after any category was created, renamed, moved or deleted.
    /// Sent before the [`ServerMsg::ChannelsUpdated`] that goes with it.
    CategoriesUpdated(Vec<Category>),
    /// Answer to [`ClientMsg::FetchUser`].
    KnownUser(KnownUser),
    /// Answer to [`ClientMsg::FetchUser`] for an identity this server has never seen.
    UserUnknown {
        uid: String,
    },
    /// A [`ClientMsg::SendText`] came too soon and wasn't stored. Try again after
    /// `retry_after_ms`.
    TextTooSoon {
        channel: ChannelId,
        retry_after_ms: u32,
        reason: TextLimit,
    },
    /// Sent once after the welcome by servers that offer GIF search (see [`gifs`]). Servers
    /// without it never send this.
    GifSearch(gifs::GifSearch),
    /// Every live video stream on the server, after any started, stopped or changed, or one of yours
    /// gained or lost a viewer. Also sent right after [`ServerMsg::Welcome`].
    VideoStreams(Vec<video::VideoStream>),
    /// Answer to [`ClientMsg::StartVideo`]: the stream is live with this (possibly clamped) size
    /// and frame rate. Keep frames within `limits`.
    VideoAccepted {
        stream: video::StreamId,
        request: video::ShareRequest,
        limits: video::VideoLimits,
    },
    /// One of your streams ended or was refused without you asking (you left the voice channel,
    /// say).
    VideoStopped {
        stream: video::StreamId,
        reason: String,
    },
    /// A viewer needs a keyframe from one of your streams. Send one soon.
    KeyframeRequested {
        stream: video::StreamId,
        /// From its AV1 encoder, not the H.264 one (see [`video`]).
        #[serde(default)]
        av1: bool,
    },
    /// This server's video limits, sent right after [`ServerMsg::Welcome`] so a client can offer
    /// only sizes and frame rates the server allows.
    VideoLimits(video::Limits),
    /// Direct messages for you: everything queued, right after the welcome (in batches of at
    /// most [`dm::DM_BATCH`]), then each new one as it arrives. Acknowledge with
    /// [`ClientMsg::AckDms`] or they come again on the next connect.
    DirectMessages(Vec<Dm>),
    /// The server stored the DM with this nonce for `to`. That's the server's word that it took
    /// the message, not proof that `to` gets it: don't show it as delivered, and don't let it
    /// stand for the other servers the two share.
    DmStored {
        to: String,
        #[serde(with = "serde_bytes")]
        nonce: [u8; 24],
    },
    /// The server didn't take the DM with this nonce.
    DmRejected {
        to: String,
        #[serde(with = "serde_bytes")]
        nonce: [u8; 24],
        reason: DmRejectReason,
    },
    /// `session` is typing in `channel`. Show it for [`TYPING_SHOWN_MS`], or until their message
    /// arrives or they leave.
    Typing {
        channel: ChannelId,
        session: SessionId,
    },
    /// You were taken out of voice because `session`, another session of your identity (another
    /// device), joined a voice channel. The [`ServerMsg::UserUpdated`] that shows you leaving
    /// follows.
    VoiceMovedElsewhere {
        session: SessionId,
    },
    /// Answer to [`ClientMsg::FetchMembers`]: up to [`MAX_MEMBERS_LISTED`] members, most
    /// recently seen first. Banned identities are left out.
    Members(Vec<Member>),
    /// A member's roles changed (or they were banned: then `banned` is set and clients drop
    /// them from any member list, until another without it says their ban was lifted). Sent to
    /// everyone; online members also get [`ServerMsg::UserUpdated`].
    MemberUpdated(Member),
    /// Answer to [`AdminAction::PruneMembers`]: how many were (or, for a dry run, would be)
    /// removed.
    PruneResult {
        count: u32,
        dry_run: bool,
    },
    /// These members were pruned; drop them from member lists.
    MembersRemoved {
        uids: Vec<String>,
    },
    /// The full role list, after any role was created, changed, moved or deleted. Member role
    /// changes arrive as [`ServerMsg::UserUpdated`]; deleting a role also strips it from members
    /// without a separate update.
    RolesUpdated(Vec<Role>),
    /// Answer to [`AdminAction::UpdateRole`], once it's over: any [`ServerMsg::RolesUpdated`] it
    /// brought, or [`ServerMsg::Error`] that says why it was refused, came before this. Only
    /// clients from [`role_icon::SINCE`] are sent this.
    RoleUpdateDone {
        role: RoleId,
    },
    /// A message was deleted.
    MessageDeleted {
        channel: ChannelId,
        message: MessageId,
    },
    /// Answer to [`ClientMsg::Challenge`].
    Challenge {
        #[serde(with = "serde_bytes")]
        nonce: [u8; 32],
    },
    /// Answer to [`ClientMsg::FetchHistoryBefore`]: the messages just before `before`, oldest
    /// first. `start` means there are none older.
    HistoryBefore {
        channel: ChannelId,
        before: MessageId,
        messages: Vec<TextMessage>,
        start: bool,
    },
    /// Every message your identity has scheduled on this server, soonest first. Sent after the
    /// welcome and whenever the list changes (one is added, cancelled, posted or fails).
    ScheduledTexts(Vec<ScheduledText>),
    /// A message was edited: the whole message as it is now, with [`TextMessage::edited_at`]
    /// set. Replace the copy you have; it isn't new, so nobody is notified.
    MessageEdited(TextMessage),
    /// Answer to [`AdminAction::ServerUpdate`].
    ServerUpdate(ServerUpdateState),
    /// Answer to [`ClientMsg::FetchPins`]: the channel's pinned messages, most recently pinned
    /// first.
    Pins {
        channel: ChannelId,
        messages: Vec<TextMessage>,
    },
    /// A message was pinned or unpinned: the whole message as it is now, [`TextMessage::pinned`]
    /// saying which. Replace the copy you have.
    PinChanged(TextMessage),
    /// `session` played a sound in your voice channel (maybe you). Sent to everyone in it.
    SoundPlayed {
        session: SessionId,
        sound: SoundId,
    },
    /// Answer to [`ClientMsg::FetchSound`]: the clip, or `None` if the server doesn't have it.
    SoundClip {
        hash: ImageHash,
        #[serde(with = "serde_bytes")]
        bytes: Option<Vec<u8>>,
    },
    /// `uid` reacted to a message with `emoji` (`added`), or took that reaction back. Fold it in
    /// with [`reaction::apply`]. Only clients from [`reaction::SINCE`] are sent this.
    Reacted {
        channel: ChannelId,
        message: MessageId,
        emoji: String,
        uid: String,
        added: bool,
    },
    /// Answer to [`ClientMsg::SearchMessages`]: up to [`search::SEARCH_PAGE`] matching messages,
    /// newest first. Their reactions are left out.
    SearchResults {
        id: u32,
        messages: Vec<TextMessage>,
        /// There may be more: ask again with this as `before`.
        #[serde(default)]
        next: Option<MessageId>,
    },
    /// Answer to [`ClientMsg::SearchMessages`] that couldn't be searched for, and why.
    SearchFailed {
        id: u32,
        reason: String,
    },
    /// Answer to [`ClientMsg::FetchHistoryAround`]: `message` and those just before and after it,
    /// oldest first. If it isn't there (it was deleted, was never in that channel, or you can't see
    /// the channel) it isn't among them, and there may be none at all. `start` and `end` mean
    /// there are none older and none newer.
    HistoryAround {
        channel: ChannelId,
        message: MessageId,
        messages: Vec<TextMessage>,
        start: bool,
        end: bool,
    },
    /// The server has the first `received` bytes of your upload. When that's all of it, the
    /// file is stored and a message can name it.
    UploadProgress {
        id: AttachmentId,
        received: u64,
    },
    /// Your upload was turned down or gave out. Nothing of it is kept.
    UploadRefused {
        id: AttachmentId,
        reason: String,
    },
    /// Answer to [`ClientMsg::FetchAttachment`]: the bytes from `offset`, of `total`.
    AttachmentChunk {
        id: AttachmentId,
        offset: u64,
        total: u64,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    /// There's no such file, or you can't see it.
    AttachmentUnavailable {
        id: AttachmentId,
    },
    /// What you have and haven't read in these text channels: the answer to
    /// [`ClientMsg::FetchReadState`] or [`ClientMsg::MarkRead`], or news that another of your
    /// devices read them. Channels that aren't listed haven't changed.
    ReadState(Vec<ChannelRead>),
    /// Answer to [`ClientMsg::FetchMentions`] with the same `id`: up to [`reads::MENTIONS_PAGE`]
    /// messages, newest first. Their reactions are left out. There may be none and still be more.
    Mentions {
        #[serde(default)]
        id: u32,
        messages: Vec<TextMessage>,
        /// There may be more: ask again with this as `before`.
        #[serde(default)]
        next: Option<MessageId>,
    },
    /// The UID of the server's owner (see [`perms`]), or `None` if it has none. Sent right after
    /// [`ServerMsg::Welcome`] if it has one, and to everyone when it changes. Only clients from
    /// [`perms::OWNER_SINCE`] are sent this.
    ServerOwner {
        uid: Option<String>,
    },
    /// The slash commands you can run and the pictures of webhooks and apps, in the channels you
    /// can see. Sent after the welcome if there are any, and whenever that may have changed.
    Available(integration::Available),
    /// Answer to [`ClientMsg::FetchIntegrations`]. Also follows [`ServerMsg::IntegrationDone`].
    Integrations(integration::Integrations),
    /// The change you asked for with [`AdminAction::Integration`] was made, or `error` says why
    /// not.
    IntegrationDone {
        id: u32,
        error: Option<String>,
        /// The URL of a webhook, or the signing secret of an app, that this made or gave a new
        /// one. The server can't show it again.
        secret: Option<(integration::SecretFor, integration::Secret)>,
    },
    /// A command you ran is finished. `error` says why if it didn't work, for you alone.
    CommandDone {
        id: u32,
        /// The app said something, which came before this as a [`ServerMsg::Text`].
        posted: bool,
        error: Option<String>,
    },
    /// Answer to [`ClientMsg::FetchBans`] with the same `after`: up to [`bans::BANS_PAGE`] bans, by
    /// UID.
    Bans {
        #[serde(default)]
        after: Option<String>,
        bans: Vec<bans::Ban>,
        /// There may be more: ask again with this as `after`.
        #[serde(default)]
        next: Option<String>,
    },
    /// Someone was banned. Only for people with `BAN_MEMBERS`, from [`bans::SINCE`].
    BanAdded(bans::Ban),
    /// A ban was lifted. Only for people with `BAN_MEMBERS`, from [`bans::SINCE`].
    BanLifted {
        uid: String,
    },
    /// You're timed out, on every device (see [`timeouts`]), or with `None`, not any more. Sent
    /// after the welcome if you are, and whenever it changes. Clients before [`timeouts::SINCE`]
    /// get it as a [`ServerMsg::Error`].
    TimedOut(Option<timeouts::OwnTimeout>),
    /// Answer to [`ClientMsg::FetchTimeouts`] with the same `after`: up to
    /// [`timeouts::TIMEOUTS_PAGE`] timeouts, by UID.
    Timeouts {
        #[serde(default)]
        after: Option<String>,
        timeouts: Vec<timeouts::Timeout>,
        /// There may be more: ask again with this as `after`.
        #[serde(default)]
        next: Option<String>,
    },
    /// Someone was timed out, or theirs was replaced. Only for people with `TIMEOUT_MEMBERS`, from
    /// [`timeouts::SINCE`].
    TimeoutSet(timeouts::Timeout),
    /// Someone's timeout is over, early or not. Only for people with `TIMEOUT_MEMBERS`, from
    /// [`timeouts::SINCE`].
    TimeoutEnded {
        uid: String,
    },
    /// Answer to [`ClientMsg::FetchAuditLog`] with the same `before` and `filter`: up to
    /// [`audit::PAGE`] entries, newest first.
    AuditLog {
        #[serde(default)]
        before: Option<i64>,
        #[serde(default)]
        filter: audit::AuditFilter,
        entries: Vec<audit::AuditEntry>,
        /// There may be more: ask again with this as `before`.
        #[serde(default)]
        next: Option<i64>,
    },
    /// Something was just logged. Only for people with `VIEW_AUDIT_LOG`, from [`audit::SINCE`].
    /// One that happens while a page is on its way may be in both.
    AuditLogged(audit::AuditEntry),
    /// Answer to [`ClientMsg::FetchHeld`]: every message you may see waiting, oldest first. Since
    /// [`automod::SINCE`], like the next three.
    HeldMessages(Vec<automod::HeldMessage>),
    /// A message was held for a moderator instead of being sent. For its author and the moderators.
    MessageHeld(automod::HeldMessage),
    /// One isn't waiting any more. For the same people. If it was approved, its
    /// [`ServerMsg::Text`] is next.
    HeldReviewed(automod::HeldReview),
    /// AutoMod's list, in order. Answer to [`ClientMsg::FetchAutomodWords`], and to everyone with
    /// `EDIT_SERVER` when it changes.
    AutomodWords(Vec<String>),
    /// How signing in stands for you: after the welcome if the server offers it, and to all your
    /// devices when it changes. Since [`sign_in::SINCE`], like the next five.
    SignIn(sign_in::SignIn),
    /// Open `url` in the browser to sign in. Answer to [`ClientMsg::StartSignIn`].
    SignInStarted {
        url: String,
    },
    /// Signing in didn't work, and why.
    SignInFailed {
        message: String,
    },
    /// Signing in worked, but nothing has come of it yet: the account has these other identities
    /// here. Pick who to be, and hand the code in again (see [`sign_in`]).
    IdentityFound {
        found: Vec<sign_in::Found>,
    },
    /// [`ClientMsg::StoreBackup`] wasn't taken, and why.
    BackupRefused {
        message: String,
    },
    /// You're signed out here. Open `url` in the browser to sign out at the provider too. Empty if
    /// you weren't signed in.
    SignedOut {
        url: String,
    },
}

/// What a browser's `Hello` signs instead of TLS keying material: the server's nonce, bound to
/// the domain of the site the browser fetched `/api/info` from.
///
/// The domain stops a malicious server relaying its visitors' signatures to another server. The
/// victim signs the malicious server's domain, so the real server, which checks against its
/// own domain, rejects the relayed signature. So the browser must take the domain from the
/// address it was given, never from anything the server says.
pub fn web_auth_material(nonce: &[u8; 32], domain: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"fireside-web-auth\0");
    hash.update(domain.trim_end_matches('.').to_ascii_lowercase().as_bytes());
    hash.update([0]);
    hash.update(nonce);
    hash.finalize().into()
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("connection closed")]
    Closed,
    #[error("frame of {0} bytes exceeds the limit")]
    TooLarge(usize),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("couldn't encode a message: {0}")]
    Encode(String),
    /// The frame arrived whole but isn't a message this build understands: most likely one from
    /// a newer peer (see the crate docs on mixed versions). The stream is still in step, so skip
    /// it and read on.
    #[error("unknown or malformed message: {0}")]
    Unknown(String),
}

/// Writes one frame: a big-endian `u32` length, then the CBOR body.
pub async fn write_frame<W, T>(w: &mut W, msg: &T) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    w.write_all(&encode_frame(msg)?).await?;
    Ok(())
}

/// The frame [`write_frame`] writes for `msg`.
fn encode_frame<T: Serialize>(msg: &T) -> Result<Vec<u8>, FrameError> {
    let mut buf = vec![0u8; 4];
    ciborium::into_writer(msg, &mut buf).map_err(|e| FrameError::Encode(e.to_string()))?;
    let len = buf.len() - 4;
    if len > MAX_FRAME {
        return Err(FrameError::TooLarge(len));
    }
    buf[..4].copy_from_slice(&(len as u32).to_be_bytes());
    Ok(buf)
}

/// How many bytes [`write_frame`] would write for `msg`, without building the frame.
pub fn frame_len<T: Serialize>(msg: &T) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(4);
    // Counting can't fail; a message that can't be encoded counts up to where it stopped.
    let _ = ciborium::into_writer(msg, &mut count);
    count.0
}

/// Reads one frame written by [`write_frame`]. A clean end of stream before a frame starts
/// returns [`FrameError::Closed`]; a frame that isn't a known message returns
/// [`FrameError::Unknown`] and leaves the stream ready for the next one.
pub async fn read_frame<R, T>(r: &mut R) -> Result<T, FrameError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let body = read_raw_frame(r).await?;
    ciborium::from_reader(body.as_slice()).map_err(|e| FrameError::Unknown(e.to_string()))
}

/// Reads one frame's body without decoding it.
pub async fn read_raw_frame<R>(r: &mut R) -> Result<Vec<u8>, FrameError>
where
    R: AsyncRead + Unpin,
{
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Err(FrameError::Closed),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(FrameError::TooLarge(len));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).await?;
    Ok(body)
}

/// The whole frame a server sends a client that connected with [`LEGACY_ALPN`] (version 15 or
/// older): `ServerMsg::Rejected(RejectReason::VersionMismatch { server: PROTOCOL_VERSION })` as
/// those clients encode it, so they show "protocol mismatch" rather than a connection error.
/// Every legacy version had `Rejected` as the second `ServerMsg` variant and `VersionMismatch`
/// as the first `RejectReason`, which is all postcard's positional encoding cares about.
pub fn legacy_rejection() -> Vec<u8> {
    #[derive(Serialize)]
    enum LegacyServerMsg {
        _Welcome,
        Rejected(LegacyReason),
    }
    #[derive(Serialize)]
    enum LegacyReason {
        VersionMismatch { server: u32 },
    }
    let msg = LegacyServerMsg::Rejected(LegacyReason::VersionMismatch { server: PROTOCOL_VERSION });
    let body = postcard::to_stdvec(&msg).expect("a fixed message always encodes");
    let mut frame = (body.len() as u32).to_be_bytes().to_vec();
    frame.extend_from_slice(&body);
    frame
}

/// Trims a nickname and checks its length. Returns `None` if it's unusable.
pub fn clean_nickname(raw: &str) -> Option<String> {
    clean_name(raw, MAX_NICKNAME_CHARS)
}

/// Trims a single-line name (server or channel) and checks it's 1..=`max` characters.
pub fn clean_name(raw: &str, max: usize) -> Option<String> {
    let name = raw.trim();
    let chars = name.chars().count();
    (chars > 0 && chars <= max && !name.chars().any(char::is_control)).then(|| name.to_owned())
}

/// Checks a role colour is a valid `0xRRGGBB`.
pub fn clean_color(color: Option<RoleColor>) -> Option<Option<RoleColor>> {
    match color {
        Some(c) if c > 0xFF_FF_FF => None,
        c => Some(c),
    }
}

/// Trims a channel topic and checks its length. Empty is fine; `None` means it's unusable.
pub fn clean_topic(raw: &str) -> Option<String> {
    let topic = raw.trim();
    (topic.chars().count() <= MAX_TOPIC_CHARS && !topic.chars().any(char::is_control)).then(|| topic.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_round_trip() {
        let msg = ClientMsg::SendText {
            channel: 3,
            body: "hi".into(),
            pings: vec!["uid".into()],
            role_pings: vec![2],
            reply_to: Some(7),
            attachments: vec![AttachmentId([7; 16])],
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &msg).await.unwrap();
        let back: ClientMsg = read_frame(&mut buf.as_slice()).await.unwrap();
        assert_eq!(back, msg);
        let end: Result<ClientMsg, _> = read_frame(&mut &[][..]).await;
        assert!(matches!(end, Err(FrameError::Closed)));
    }

    /// Writes each message as a frame, back to back.
    async fn frames<T: Serialize>(msgs: &[T]) -> Vec<u8> {
        let mut buf = Vec::new();
        for msg in msgs {
            write_frame(&mut buf, msg).await.unwrap();
        }
        buf
    }

    #[tokio::test]
    async fn unknown_messages_are_skipped() {
        // A newer peer's message set: one variant this build has never heard of.
        #[derive(Serialize)]
        enum Newer {
            Hologram { depth: u32 },
            Typing { channel: ChannelId },
        }
        let buf = frames(&[Newer::Hologram { depth: 3 }, Newer::Typing { channel: 7 }]).await;
        let mut r = buf.as_slice();
        assert!(matches!(read_frame::<_, ClientMsg>(&mut r).await, Err(FrameError::Unknown(_))));
        // The stream is still in step: the next frame reads fine.
        assert_eq!(read_frame::<_, ClientMsg>(&mut r).await.unwrap(), ClientMsg::Typing { channel: 7 });
    }

    #[tokio::test]
    async fn unknown_statuses_read_as_online() {
        #[derive(Serialize)]
        enum Newer {
            Away,
            Streaming,
        }
        let buf = frames(&[Newer::Streaming, Newer::Away]).await;
        let mut r = buf.as_slice();
        assert_eq!(read_frame::<_, Presence>(&mut r).await.unwrap(), Presence::Online);
        assert_eq!(read_frame::<_, Presence>(&mut r).await.unwrap(), Presence::Away);
    }

    #[tokio::test]
    async fn fields_come_and_go() {
        // A newer peer added a field; this build ignores it.
        #[derive(Serialize)]
        enum Newer {
            DeleteMessage { channel: ChannelId, message: MessageId, reason: String },
        }
        let buf = frames(&[Newer::DeleteMessage { channel: 1, message: 2, reason: "spam".into() }]).await;
        let msg: ClientMsg = read_frame(&mut buf.as_slice()).await.unwrap();
        assert_eq!(msg, ClientMsg::DeleteMessage { channel: 1, message: 2 });
    }

    #[tokio::test]
    async fn searches_leave_room_to_grow() {
        // A search from a peer that leaves out the filters, and one with a filter to come.
        #[derive(Serialize)]
        struct Query {
            text: String,
            has_image: bool,
        }
        #[derive(Serialize)]
        enum Newer {
            SearchMessages { id: u32, query: Query },
        }
        let query = Query { text: "raid".into(), has_image: true };
        let buf = frames(&[Newer::SearchMessages { id: 4, query }]).await;
        let msg: ClientMsg = read_frame(&mut buf.as_slice()).await.unwrap();
        let query = SearchQuery { text: "raid".into(), ..Default::default() };
        assert_eq!(msg, ClientMsg::SearchMessages { id: 4, query, before: None });
    }

    #[tokio::test]
    async fn read_state_leaves_room_to_grow() {
        // From a server that says more about a channel, and one that leaves out all it can.
        #[derive(Serialize)]
        struct Read {
            channel: ChannelId,
            latest: MessageId,
            read: MessageId,
            muted: bool,
        }
        #[derive(Serialize)]
        enum Newer {
            ReadState(Vec<Read>),
        }
        let buf = frames(&[Newer::ReadState(vec![Read { channel: 3, latest: 9, read: 7, muted: true }])]).await;
        let msg: ServerMsg = read_frame(&mut buf.as_slice()).await.unwrap();
        let read = ChannelRead { channel: 3, latest: 9, read: 7, ..Default::default() };
        assert_eq!(msg, ServerMsg::ReadState(vec![read]));
        // Everything there is to say fits easily.
        let all = vec![ChannelRead { channel: i64::MAX, latest: i64::MAX, ..Default::default() }; MAX_CHANNELS];
        assert!(frame_len(&ServerMsg::ReadState(all)) < 16 * 1024);
    }

    #[tokio::test]
    async fn older_clients_messages_have_no_attachments() {
        #[derive(Serialize)]
        enum Old {
            SendText {
                channel: ChannelId,
                body: String,
                pings: Vec<String>,
                role_pings: Vec<RoleId>,
                reply_to: Option<MessageId>,
            },
        }
        let old = Old::SendText { channel: 1, body: "hi".into(), pings: vec![], role_pings: vec![], reply_to: None };
        let buf = frames(&[old]).await;
        let msg: ClientMsg = read_frame(&mut buf.as_slice()).await.unwrap();
        assert!(matches!(msg, ClientMsg::SendText { attachments, .. } if attachments.is_empty()));
    }

    #[tokio::test]
    async fn older_clients_say_hello_without_a_sign_in() {
        #[derive(Serialize)]
        enum Old {
            Hello {
                version: u32,
                #[serde(with = "serde_bytes")]
                public_key: [u8; 32],
                counter: u64,
                nickname: String,
                avatar: Option<ImageHash>,
                #[serde(with = "serde_bytes")]
                signature: Vec<u8>,
                privilege_key: Option<String>,
                profile: UserProfile,
            },
        }
        let old = Old::Hello {
            version: 52,
            public_key: [1; 32],
            counter: 7,
            nickname: "ash".into(),
            avatar: None,
            signature: vec![2; 64],
            privilege_key: None,
            profile: UserProfile::default(),
        };
        let buf = frames(&[old]).await;
        let msg: ClientMsg = read_frame(&mut buf.as_slice()).await.unwrap();
        assert!(matches!(msg, ClientMsg::Hello { version: 52, sign_in: None, .. }));
    }

    #[test]
    fn sign_in_links_stay_out_of_what_is_logged() {
        let reason = RejectReason::SignInRequired { provider: "example.com".into(), url: "https://x/?ticket=t".into() };
        assert_eq!(reason.to_string(), "you need to sign in with example.com");
    }

    #[tokio::test]
    async fn file_chunks_stay_compact() {
        let id = AttachmentId([0xEE; 16]);
        let data = vec![0xAB; attachment::CHUNK];
        let up = ClientMsg::UploadChunk { id, data: data.clone() };
        let down = ServerMsg::AttachmentChunk { id, offset: 1 << 26, total: attachment::MAX_FILE_BYTES, data };
        for len in [frame_len(&up), frame_len(&down)] {
            assert!(len < attachment::CHUNK + 128, "{len} bytes");
        }
        let buf = frames(std::slice::from_ref(&up)).await;
        assert_eq!(read_frame::<_, ClientMsg>(&mut buf.as_slice()).await.unwrap(), up);
    }

    #[tokio::test]
    async fn bytes_stay_compact() {
        let bytes = vec![0xAB; MAX_IMAGE_BYTES];
        let buf = frames(&[ClientMsg::UploadImage { bytes: bytes.clone() }]).await;
        assert!(buf.len() < MAX_IMAGE_BYTES + 64, "{} bytes", buf.len());
        assert_eq!(read_frame::<_, ClientMsg>(&mut buf.as_slice()).await.unwrap(), ClientMsg::UploadImage { bytes });
    }

    #[tokio::test]
    async fn frame_len_is_what_write_frame_writes() {
        let text = ClientMsg::SendText {
            channel: 3,
            body: "hi".repeat(300),
            pings: vec!["uid".into()],
            role_pings: vec![2],
            reply_to: None,
            attachments: vec![],
        };
        for msg in [text, ClientMsg::UploadImage { bytes: vec![0xAB; 70_000] }, ClientMsg::LeaveVoice] {
            assert_eq!(frame_len(&msg), frames(std::slice::from_ref(&msg)).await.len(), "{msg:?}");
        }
    }

    #[test]
    fn legacy_clients_read_the_rejection() {
        // postcard: length, variant 1 (`Rejected`), variant 0 (`VersionMismatch`), then the
        // version as a varint.
        let mut expected = vec![0, 0, 0, 3, 1, 0];
        const { assert!(PROTOCOL_VERSION < 128, "update the varint below") };
        expected.push(PROTOCOL_VERSION as u8);
        assert_eq!(legacy_rejection(), expected);
    }

    fn user(session: SessionId, uid: &str, voice_channel: Option<ChannelId>) -> UserInfo {
        UserInfo {
            session,
            uid: uid.into(),
            nickname: format!("{uid}-{session}"),
            avatar: None,
            roles: Vec::new(),
            first_seen: 0,
            voice_channel,
            voice: VoiceState::default(),
            security_level: 8,
            profile: UserProfile::default(),
            public_key: [0; 32],
            presence: Presence::Online,
            idle: false,
            entry_sound: None,
        }
    }

    #[test]
    fn shown_presence_turns_idle_online_into_away() {
        let mut u = user(1, "a", None);
        assert_eq!(u.shown_presence(), Presence::Online);
        u.idle = true;
        assert_eq!(u.shown_presence(), Presence::Away);
        for p in [Presence::DoNotDisturb, Presence::Invisible, Presence::Away] {
            u.presence = p;
            assert_eq!(u.shown_presence(), p, "idle doesn't change a status picked by hand");
        }
        for p in Presence::ALL {
            assert_eq!(Presence::from_key(p.key()), Some(p));
        }
        assert_eq!(Presence::from_key("busy"), None);
    }

    #[test]
    fn people_are_listed_once() {
        let users =
            [user(1, "a", None), user(2, "b", None), user(3, "a", Some(9)), user(4, "a", None), user(5, "c", None)];
        let sessions = |prefer| people(&users, prefer).iter().map(|u| u.session).collect::<Vec<_>>();
        // The session in voice wins, wherever it is.
        assert_eq!(sessions(None), [3, 2, 5]);
        assert_eq!(sessions(Some(4)), [3, 2, 5]);
        // Otherwise your own session, otherwise the first.
        let users = [user(1, "a", None), user(2, "b", None), user(4, "a", None)];
        assert_eq!(people(&users, Some(4)).iter().map(|u| u.session).collect::<Vec<_>>(), [4, 2]);
        assert_eq!(people(&users, Some(2)).iter().map(|u| u.session).collect::<Vec<_>>(), [1, 2]);
    }

    /// The hash lookup in [`people`] picks the same sessions, in the same order, as looking
    /// through everyone already picked did.
    #[test]
    fn people_match_a_plain_search() {
        fn plain(users: &[UserInfo], prefer: Option<SessionId>) -> Vec<&UserInfo> {
            let mut out: Vec<&UserInfo> = Vec::new();
            for user in users {
                match out.iter_mut().find(|p| p.uid == user.uid) {
                    None => out.push(user),
                    Some(pick) => {
                        let rank = |u: &UserInfo| (u.voice_channel.is_some(), Some(u.session) == prefer);
                        if rank(user) > rank(pick) {
                            *pick = user;
                        }
                    }
                }
            }
            out
        }
        let mut seed = 7u64;
        let mut next = |below: u64| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) % below
        };
        for round in 0..200 {
            let users: Vec<UserInfo> = (0..next(60))
                .map(|session| {
                    let uid = format!("uid{}", next(20));
                    user(session as SessionId, &uid, (next(3) == 0).then_some(1))
                })
                .collect();
            let prefer = (round % 4 != 0).then(|| next(60) as SessionId);
            let sessions = |list: Vec<&UserInfo>| list.iter().map(|u| u.session).collect::<Vec<_>>();
            assert_eq!(sessions(people(&users, prefer)), sessions(plain(&users, prefer)));
        }
    }

    #[test]
    fn nicknames_are_trimmed_and_bounded() {
        assert_eq!(clean_nickname("  ash "), Some("ash".into()));
        assert_eq!(clean_nickname("   "), None);
        assert_eq!(clean_nickname(&"x".repeat(MAX_NICKNAME_CHARS + 1)), None);
    }

    #[test]
    fn topics_may_be_empty_but_not_long() {
        assert_eq!(clean_topic("  "), Some(String::new()));
        assert_eq!(clean_topic(" rules: be nice "), Some("rules: be nice".into()));
        assert_eq!(clean_topic("two\nlines"), None);
        assert_eq!(clean_topic(&"x".repeat(MAX_TOPIC_CHARS + 1)), None);
    }

    #[test]
    fn voice_settings_clamp() {
        let s = VoiceSettings { codec: VoiceCodec::OpusMusic, bitrate: 1 }.clamped();
        assert_eq!(s.bitrate, VoiceSettings::MIN_BITRATE);
        assert_eq!(VoiceSettings::new(1_000_000).bitrate, VoiceSettings::MAX_BITRATE);
        assert!(VoiceState { self_deaf: true, ..Default::default() }.silenced());
        assert!(!VoiceState { self_mute: true, ..Default::default() }.deafened());
    }
}

#[cfg(test)]
mod voice_settings_tests {
    use super::*;

    #[test]
    fn choices_are_in_range() {
        let choices = VoiceSettings::BITRATE_CHOICES;
        assert!(choices.windows(2).all(|w| w[0] < w[1]), "not ascending");
        for kbps in choices {
            assert_eq!(VoiceSettings::new(kbps * 1000).bitrate, kbps * 1000, "{kbps} kbps out of range");
        }
        assert_eq!(*choices.last().unwrap() * 1000, VoiceSettings::MAX_BITRATE);
    }

    #[test]
    fn codec_follows_bitrate() {
        assert_eq!(VoiceSettings::default().clamped(), VoiceSettings::default());
        assert_eq!(VoiceSettings::new(16_000).codec, VoiceCodec::OpusVoice);
        assert_eq!(VoiceSettings::new(95_999).codec, VoiceCodec::OpusVoice);
        assert_eq!(VoiceSettings::new(96_000).codec, VoiceCodec::OpusMusic);
        assert_eq!(VoiceSettings::new(510_000).codec, VoiceCodec::OpusMusic);
        // Whatever a peer or an old database row says is replaced.
        let old = |codec, kbps: u32| VoiceSettings { codec, bitrate: kbps * 1000 }.clamped();
        assert_eq!(old(VoiceCodec::OpusVoice, 128), VoiceSettings::new(128_000));
        assert_eq!(old(VoiceCodec::OpusMusic, 64), VoiceSettings::new(64_000));
    }

    #[test]
    fn frame_length_follows_bitrate() {
        let frame = |kbps: u32| VoiceSettings::new(kbps * 1000).frame_ms();
        assert_eq!(VoiceSettings::default().frame_ms(), 20);
        assert_eq!(frame(384), 20);
        assert_eq!(frame(385), 10);
        assert_eq!(frame(510), 10);
    }
}
