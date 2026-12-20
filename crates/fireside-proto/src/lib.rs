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

pub mod voice;

/// Bumped on any incompatible wire change.
pub const PROTOCOL_VERSION: u32 = 1;
/// QUIC ALPN identifier.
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

pub type ChannelId = i64;
pub type SessionId = u32;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelKind {
    Text,
    Voice,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Channel {
    pub id: ChannelId,
    pub name: String,
    pub kind: ChannelKind,
    pub position: i32,
}

/// A connected user, as other users see them.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct UserInfo {
    pub session: SessionId,
    /// Stable identity UID (see `fireside-identity`).
    pub uid: String,
    pub nickname: String,
    /// Server groups, e.g. `"admin"`.
    pub groups: Vec<String>,
    pub voice_channel: Option<ChannelId>,
}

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
        /// ed25519 signature over the TLS exported keying material. 64 bytes.
        signature: Vec<u8>,
        /// One-time privilege key (like a TeamSpeak token) that grants a server group.
        privilege_key: Option<String>,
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
    /// The same identity is already connected.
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
    },
    Rejected(RejectReason),
    UserJoined(UserInfo),
    UserLeft {
        session: SessionId,
    },
    UserMoved {
        session: SessionId,
        voice_channel: Option<ChannelId>,
    },
    Text(TextMessage),
    History {
        channel: ChannelId,
        messages: Vec<TextMessage>,
    },
    /// A request failed; the connection stays up.
    Error {
        message: String,
    },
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
}
