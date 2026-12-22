//! What you've read: how far each identity has read every text channel, kept by the server, so
//! all of its devices agree and one that was offline can catch up.
//!
//! A read position is a message id. Everything in the channel up to it is read, and it only ever
//! moves forward: a device that's behind can't take back what another has read. It's the same
//! position IRC clients set and get with `MARKREAD` (`draft/read-marker`). An identity that has
//! never read a channel starts from when it joined the server, not from the channel's beginning.
//!
//! A client asks for everything with [`crate::ClientMsg::FetchReadState`], says what it has shown
//! its person with [`crate::ClientMsg::MarkRead`], and hears what other devices read as another
//! [`crate::ServerMsg::ReadState`]. Between those it counts new messages itself, from
//! [`crate::ServerMsg::Text`]. [`crate::ClientMsg::FetchMentions`] lists the messages that mention
//! you. All of it is only about the text channels you can see and only ever yours; nobody is told
//! what someone else has read.
//!
//! None of it says when to make a sound or flash: that's up to each client, for messages that
//! arrive as they happen. What's caught up on is only counted.
//!
//! Direct messages aren't part of this. The server doesn't keep them, and isn't told which you've
//! read.

use serde::{Deserialize, Serialize};

use crate::{ChannelId, MessageId};

/// The protocol version that added read positions and the list of mentions. On older servers a
/// client only knows what arrived while it was connected.
pub const READS_SINCE: u32 = 31;
/// The server counts no further than this. Clients show it as "99+".
pub const MAX_COUNT: u32 = 100;
/// Most messages in one [`crate::ServerMsg::Mentions`].
pub const MENTIONS_PAGE: usize = 25;

/// What one identity has and hasn't read of a text channel.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelRead {
    pub channel: ChannelId,
    /// The channel's newest message when this was counted, or 0. Any that arrive with a higher id
    /// aren't counted here.
    pub latest: MessageId,
    /// Everything up to and including this message is read, or 0. It may have been deleted, and
    /// may be newer than `latest` if it was, so only compare it.
    pub read: MessageId,
    /// The oldest unread message.
    #[serde(default)]
    pub first_unread: Option<MessageId>,
    /// Messages by others after `read`, up to [`MAX_COUNT`].
    #[serde(default)]
    pub unread: u32,
    /// How many of those mention you: by name, with a role you have, with `@everyone`, or with
    /// `@here` while you were connected. Up to [`MAX_COUNT`].
    #[serde(default)]
    pub mentions: u32,
}
