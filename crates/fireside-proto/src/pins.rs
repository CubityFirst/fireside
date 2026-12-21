//! Pinned messages: a short list per text channel of messages worth keeping in view (rules,
//! links, decisions), opened from the channel's header.
//!
//! Anyone with [`crate::Permissions::PIN_MESSAGES`] pins or unpins with
//! [`crate::ClientMsg::SetPinned`], up to [`MAX_PINS`] per channel. Everyone who can see the
//! channel gets [`crate::ServerMsg::PinChanged`], and [`crate::TextMessage::pinned`] says who
//! pinned a message and when. [`crate::ClientMsg::FetchPins`] lists a channel's pins, however far
//! back in its history they are. A pinned message is still the same message: editing it changes
//! the pin's text, and deleting it unpins it.

use serde::{Deserialize, Serialize};

/// The protocol version that added pins. Older servers don't get the button.
pub const PINS_SINCE: u32 = 25;
/// Most messages one channel can have pinned.
pub const MAX_PINS: usize = 50;

/// Who pinned a message, and when.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    pub by_uid: String,
    /// Their nickname when they pinned it.
    pub by_nickname: String,
    /// Unix seconds.
    pub at: i64,
}
