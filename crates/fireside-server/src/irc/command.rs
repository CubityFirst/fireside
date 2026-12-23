//! The commands a signed-in client can send, and which of them someone who's timed out can't.

use super::line::Message;

/// A command this gateway knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Ping,
    Pong,
    Tagmsg,
    Quit,
    Cap,
    Privmsg,
    Notice,
    Edit,
    Join,
    Part,
    Names,
    Topic,
    List,
    Who,
    Whois,
    Mode,
    Kick,
    Timeout,
    Nick,
    Setname,
    Chathistory,
    Markread,
    Away,
    Motd,
    Lusers,
    Ison,
    Userhost,
    Version,
    /// `USER` and `PASS`, which are for signing in.
    Register,
    Authenticate,
}

impl Command {
    pub fn of(msg: &Message) -> Option<Self> {
        Some(match msg.command.as_str() {
            "PING" => Self::Ping,
            "PONG" => Self::Pong,
            "TAGMSG" => Self::Tagmsg,
            "QUIT" => Self::Quit,
            "CAP" => Self::Cap,
            "PRIVMSG" => Self::Privmsg,
            "NOTICE" => Self::Notice,
            "EDIT" => Self::Edit,
            "JOIN" => Self::Join,
            "PART" => Self::Part,
            "NAMES" => Self::Names,
            "TOPIC" => Self::Topic,
            "LIST" => Self::List,
            "WHO" => Self::Who,
            "WHOIS" => Self::Whois,
            "MODE" => Self::Mode,
            "KICK" => Self::Kick,
            "TIMEOUT" => Self::Timeout,
            "NICK" => Self::Nick,
            "SETNAME" => Self::Setname,
            "CHATHISTORY" => Self::Chathistory,
            "MARKREAD" => Self::Markread,
            "AWAY" => Self::Away,
            "MOTD" => Self::Motd,
            "LUSERS" => Self::Lusers,
            "ISON" => Self::Ison,
            "USERHOST" => Self::Userhost,
            "VERSION" => Self::Version,
            "USER" | "PASS" => Self::Register,
            "AUTHENTICATE" => Self::Authenticate,
            _ => return None,
        })
    }

    /// Whether `msg`, which is this command, takes part in the server, so someone who's timed out
    /// can't send it (see [`crate::timeouts`]). Deliberately without a catch-all: whoever adds a
    /// command has to decide.
    ///
    /// This is only so IRC answers in its own terms. What a command does is refused again where
    /// it's done, together with everything else a timeout has to keep from crossing.
    pub fn takes_part(self, msg: &Message) -> bool {
        let channel = |n: usize| msg.param(n).is_some_and(|t| t.starts_with('#'));
        match self {
            Self::Privmsg | Self::Notice => msg.param(0).is_some_and(|t| t.split(',').any(|t| t.starts_with('#'))),
            // Typing notices and the like go nowhere anyway.
            Self::Tagmsg => msg.tags.iter().any(|(k, _)| k == "+draft/react" || k == "+draft/unreact"),
            // Reading the topic is fine.
            Self::Topic => msg.param(1).is_some(),
            // As is asking for a channel's modes. The ban list is for moderators.
            Self::Mode => channel(0) && msg.param(1).is_some(),
            Self::Edit | Self::Kick | Self::Timeout | Self::Nick | Self::Setname => true,
            Self::Ping
            | Self::Pong
            | Self::Quit
            | Self::Cap
            | Self::Join
            | Self::Part
            | Self::Names
            | Self::List
            | Self::Who
            | Self::Whois
            | Self::Chathistory
            | Self::Markread
            // Whether they're there, not what they have to say: nobody sees the message.
            | Self::Away
            | Self::Motd
            | Self::Lusers
            | Self::Ison
            | Self::Userhost
            | Self::Version
            | Self::Register
            | Self::Authenticate => false,
        }
    }
}
