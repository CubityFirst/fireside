//! Fireside wire protocol.
//!
//! One QUIC connection per server carries everything:
//!
//! - **Control stream**: the first bidirectional stream the client opens. Length-prefixed
//!   [postcard](https://docs.rs/postcard) frames of [`ClientMsg`] and [`ServerMsg`] (see
//!   [`read_frame`] / [`write_frame`]). Reliable and ordered.
//! - **Voice**: unreliable QUIC datagrams (see [`voice`]). A late voice packet is useless, so
//!   nothing is retransmitted.
//!
//! The handshake is one round trip: the client's [`ClientMsg::Hello`] carries a signature over
//! TLS exported keying material (label [`AUTH_EXPORTER_LABEL`]), and the server answers with
//! [`ServerMsg::Welcome`] or [`ServerMsg::Rejected`].

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub mod emoji;
pub mod gifs;
pub mod image;
pub mod profile;
pub mod slow_mode;
pub mod voice;

/// Bumped on any incompatible wire change.
pub const PROTOCOL_VERSION: u32 = 7;
/// QUIC ALPN identifier. Stays put across protocol versions so an old client still gets a
/// readable [`RejectReason::VersionMismatch`] instead of a TLS failure.
pub const ALPN: &[u8] = b"fireside/1";
/// Default UDP port for servers.
pub const DEFAULT_PORT: u16 = 7710;
/// TLS exporter label for binding identity signatures to a connection.
pub const AUTH_EXPORTER_LABEL: &[u8] = b"EXPORTER-fireside-auth";
/// Length of exported keying material that gets signed.
pub const AUTH_EXPORTER_LEN: usize = 32;
/// TLS server name clients send. Certificates are pinned by fingerprint, not by name, so this is
/// a constant rather than the host name.
pub const TLS_SERVER_NAME: &str = "fireside";
/// Largest control frame either side accepts.
pub const MAX_FRAME: usize = 1 << 20;
/// Longest text message body, in bytes.
pub const MAX_TEXT_LEN: usize = 4000;
/// Longest nickname, in characters.
pub const MAX_NICKNAME_CHARS: usize = 32;
/// Longest server name, in characters.
pub const MAX_SERVER_NAME_CHARS: usize = 48;
/// Longest message of the day, in characters.
pub const MAX_MOTD_CHARS: usize = 500;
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

pub type ChannelId = i64;
pub type CategoryId = i64;
pub type SessionId = u32;
pub use emoji::CustomEmoji;
pub use image::{ImageFormat, ImageHash, MAX_IMAGE_BYTES};
pub use profile::{KnownUser, ProfileLink, UserProfile};
pub use slow_mode::{MAX_SLOW_MODE_SECS, TextLimit};

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelKind {
    Text,
    Voice,
}

/// Opus tuning for a voice channel, like TeamSpeak's "Opus Voice" and "Opus Music".
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VoiceCodec {
    /// Tuned for speech (Opus `VOIP` application).
    #[default]
    OpusVoice,
    /// Full band, tuned for music and streams (Opus `AUDIO` application).
    OpusMusic,
}

impl VoiceCodec {
    pub const ALL: [Self; 2] = [Self::OpusVoice, Self::OpusMusic];

    pub fn label(self) -> &'static str {
        match self {
            Self::OpusVoice => "Opus Voice",
            Self::OpusMusic => "Opus Music",
        }
    }
}

/// Audio settings for a voice channel. Everyone in the channel encodes with these.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct VoiceSettings {
    pub codec: VoiceCodec,
    /// Target bitrate in bits per second, within [`Self::MIN_BITRATE`]..=[`Self::MAX_BITRATE`].
    pub bitrate: u32,
}

impl VoiceSettings {
    pub const MIN_BITRATE: u32 = 8_000;
    pub const MAX_BITRATE: u32 = 192_000;
    pub const DEFAULT_BITRATE: u32 = 64_000;

    pub fn clamped(self) -> Self {
        Self { codec: self.codec, bitrate: self.bitrate.clamp(Self::MIN_BITRATE, Self::MAX_BITRATE) }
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
    /// Text channels: seconds each identity must wait between messages (see [`slow_mode`]).
    /// `0` is off. Always `0` for voice channels.
    pub slow_mode_secs: u32,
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

/// A connected user, as other users see them.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct UserInfo {
    pub session: SessionId,
    /// Stable identity UID (see `fireside-identity`).
    pub uid: String,
    pub nickname: String,
    /// Profile picture. Fetch the bytes with [`ClientMsg::FetchImage`].
    pub avatar: Option<ImageHash>,
    /// Server groups, e.g. `"admin"`.
    pub groups: Vec<String>,
    pub voice_channel: Option<ChannelId>,
    pub voice: VoiceState,
    /// Identity security level (see `fireside-identity`), worked out by the server.
    pub security_level: u8,
    /// Bio, links and banner colour.
    pub profile: UserProfile,
}

impl UserInfo {
    pub fn is_admin(&self) -> bool {
        self.groups.iter().any(|g| g == ADMIN_GROUP)
    }
}

/// [`ServerMsg::Kicked`] reason when the same identity connected again from elsewhere and the
/// newer connection took over.
pub const REPLACED_REASON: &str = "signed in from somewhere else";

/// The group that may change server settings and moderate users.
pub const ADMIN_GROUP: &str = "admin";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct TextMessage {
    pub id: i64,
    pub channel: ChannelId,
    pub author_uid: String,
    pub author_nickname: String,
    pub body: String,
    /// Unix seconds.
    pub sent_at: i64,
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
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum ClientMsg {
    /// First message on the control stream.
    Hello {
        version: u32,
        public_key: [u8; 32],
        /// Proof-of-work counter for the security level.
        counter: u64,
        nickname: String,
        /// Profile picture. If the server doesn't have it, it answers with
        /// [`ServerMsg::NeedImage`] after the welcome.
        avatar: Option<ImageHash>,
        /// ed25519 signature over the TLS exported keying material. 64 bytes.
        signature: Vec<u8>,
        /// One-time privilege key (like a TeamSpeak token) that grants a server group.
        privilege_key: Option<String>,
        /// Bio, links and banner colour. A server that refuses it (see
        /// [`profile::clean_profile`]) connects you with an empty one and says why.
        profile: UserProfile,
    },
    JoinVoice {
        channel: ChannelId,
    },
    LeaveVoice,
    SendText {
        channel: ChannelId,
        body: String,
    },
    /// Ask for the most recent messages in a text channel.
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
    /// Needs the admin group.
    Admin(AdminAction),
    /// Ask what the server remembers about an identity, e.g. the author of an old message.
    /// Answered with [`ServerMsg::KnownUser`] or [`ServerMsg::UserUnknown`].
    FetchUser {
        uid: String,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum AdminAction {
    /// Server name, message of the day, icon and minimum security level. An icon the server
    /// doesn't have triggers [`ServerMsg::NeedImage`] first.
    UpdateServer {
        name: String,
        motd: String,
        icon: Option<ImageHash>,
        min_security_level: u8,
    },
    /// Added at the end of `category`.
    CreateChannel {
        name: String,
        kind: ChannelKind,
        category: Option<CategoryId>,
    },
    UpdateChannel {
        channel: ChannelId,
        name: String,
        voice: VoiceSettings,
        topic: String,
        /// Slow mode interval for a text channel, clamped to [`MAX_SLOW_MODE_SECS`]. Ignored for
        /// voice channels.
        slow_mode_secs: u32,
    },
    DeleteChannel {
        channel: ChannelId,
    },
    /// Server-side mute and deafen for someone else.
    SetUserVoice {
        session: SessionId,
        server_mute: bool,
        server_deaf: bool,
    },
    /// Disconnect someone. They can come back.
    Kick {
        session: SessionId,
        reason: String,
    },
    /// Disconnect someone and refuse their identity from now on.
    Ban {
        session: SessionId,
        reason: String,
    },
    /// Added after the last category.
    CreateCategory {
        name: String,
    },
    RenameCategory {
        category: CategoryId,
        name: String,
    },
    /// Its channels move above every category rather than being deleted.
    DeleteCategory {
        category: CategoryId,
    },
    /// Puts a channel at `index` among the channels of `category` (clamped to the end).
    MoveChannel {
        channel: ChannelId,
        category: Option<CategoryId>,
        index: u32,
    },
    /// Puts a category at `index` among the categories (clamped to the end).
    MoveCategory {
        category: CategoryId,
        index: u32,
    },
    /// Take someone out of their voice channel. They stay connected and can join again.
    DisconnectVoice {
        session: SessionId,
    },
    /// Adds a custom emoji, or replaces the image of one with the same name. An image the server
    /// doesn't have triggers [`ServerMsg::NeedImage`] first. See [`emoji`] for the limits.
    AddEmoji {
        name: String,
        image: ImageHash,
    },
    DeleteEmoji {
        name: String,
    },
    /// Refused if `to` is taken.
    RenameEmoji {
        from: String,
        to: String,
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
    /// The same identity is already connected. Servers no longer send this (a new connection
    /// replaces the old one); kept so the wire format doesn't shift.
    AlreadyConnected,
}

impl std::fmt::Display for RejectReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VersionMismatch { server } => {
                write!(f, "protocol mismatch (server speaks v{server}, client speaks v{PROTOCOL_VERSION})")
            }
            Self::BadSignature => f.write_str("identity signature check failed"),
            Self::SecurityLevelTooLow { required, have } => {
                write!(f, "security level {have} is below the server's minimum of {required}")
            }
            Self::InvalidNickname => f.write_str("nickname is empty or too long"),
            Self::Banned { reason } => write!(f, "banned: {reason}"),
            Self::ServerFull => f.write_str("server is full"),
            Self::AlreadyConnected => f.write_str("this identity is already connected"),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum ServerMsg {
    Welcome {
        session: SessionId,
        server: ServerInfo,
        /// Groups granted to this identity (including any from a privilege key just redeemed).
        groups: Vec<String>,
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
        bytes: Vec<u8>,
    },
    /// Answer to [`ClientMsg::FetchImage`] for an image the server doesn't have.
    ImageUnavailable {
        hash: ImageHash,
    },
    ServerUpdated(ServerInfo),
    /// The full channel list, after any channel was created, changed or deleted.
    ChannelsUpdated(Vec<Channel>),
    /// You were removed by an admin. The connection closes right after.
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
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("connection closed")]
    Closed,
    #[error("frame of {0} bytes exceeds the limit")]
    TooLarge(usize),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("malformed frame: {0}")]
    Decode(#[from] postcard::Error),
}

/// Writes one frame: a big-endian `u32` length, then the postcard body.
pub async fn write_frame<W, T>(w: &mut W, msg: &T) -> Result<(), FrameError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let body = postcard::to_stdvec(msg)?;
    if body.len() > MAX_FRAME {
        return Err(FrameError::TooLarge(body.len()));
    }
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&(body.len() as u32).to_be_bytes());
    buf.extend_from_slice(&body);
    w.write_all(&buf).await?;
    Ok(())
}

/// Reads one frame written by [`write_frame`]. A clean end of stream before a frame starts
/// returns [`FrameError::Closed`].
pub async fn read_frame<R, T>(r: &mut R) -> Result<T, FrameError>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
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
    Ok(postcard::from_bytes(&body)?)
}

/// Trims a nickname and checks its length. Returns `None` if it's unusable.
pub fn clean_nickname(raw: &str) -> Option<String> {
    let nick = raw.trim();
    let chars = nick.chars().count();
    (chars > 0 && chars <= MAX_NICKNAME_CHARS && !nick.chars().any(char::is_control)).then(|| nick.to_owned())
}

/// Trims a single-line name (server or channel) and checks it's 1..=`max` characters.
pub fn clean_name(raw: &str, max: usize) -> Option<String> {
    let name = raw.trim();
    let chars = name.chars().count();
    (chars > 0 && chars <= max && !name.chars().any(char::is_control)).then(|| name.to_owned())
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
        let msg = ClientMsg::SendText { channel: 3, body: "hi".into() };
        let mut buf = Vec::new();
        write_frame(&mut buf, &msg).await.unwrap();
        let back: ClientMsg = read_frame(&mut buf.as_slice()).await.unwrap();
        assert_eq!(back, msg);
        let end: Result<ClientMsg, _> = read_frame(&mut &[][..]).await;
        assert!(matches!(end, Err(FrameError::Closed)));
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
        assert!(VoiceState { self_deaf: true, ..Default::default() }.silenced());
        assert!(!VoiceState { self_mute: true, ..Default::default() }.deafened());
    }
}
