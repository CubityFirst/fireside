//! Webhooks and apps: messages in text channels that come from a program, not a person.
//!
//! An **incoming webhook** belongs to one text channel. A program POSTs JSON to its secret URL on
//! the server's site, and the text shows in the channel under the webhook's name.
//!
//! An **app** adds slash commands to the channels it's in. When someone runs one
//! ([`crate::ClientMsg::RunCommand`]), the server sends the app's HTTPS endpoint a signed request
//! with who ran it, where, and what they typed after it, and posts the answer as the app. An app
//! never sees anything else.
//!
//! Both take `MANAGE_WEBHOOKS` to set up ([`crate::AdminAction::Integration`]), and only in
//! channels you can see. Their messages are ordinary [`crate::TextMessage`]s whose `author_uid` is
//! [`AuthorKind::uid`]. That has a dot in it, which no identity's UID does, so one can't be taken
//! for a member's; [`author_kind`] tells them apart. Clients and IRC users from before [`SINCE`]
//! get the marking in `author_nickname` instead.

use serde::{Deserialize, Serialize};

use crate::{ChannelId, ImageHash, clean_name};

/// The protocol version that added webhooks and apps.
pub const SINCE: u32 = 44;
/// Most webhooks a server can have.
pub const MAX_WEBHOOKS: usize = 50;
/// Most apps a server can have.
pub const MAX_APPS: usize = 20;
/// Most commands one app can have.
pub const MAX_COMMANDS: usize = 10;
/// Longest command name, in characters.
pub const MAX_COMMAND_NAME: usize = 32;
/// Longest command description, in characters.
pub const MAX_COMMAND_DESCRIPTION: usize = 100;
/// Longest text after a command, in bytes.
pub const MAX_ARGUMENTS: usize = 1000;
/// Longest app endpoint address, in bytes.
pub const MAX_ENDPOINT: usize = 500;

pub type WebhookId = i64;
pub type AppId = i64;

/// What wrote a message that no person did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AuthorKind {
    Webhook,
    App,
}

impl AuthorKind {
    /// The word for it, as in `CI bot (webhook)`.
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Webhook => "webhook",
            Self::App => "app",
        }
    }

    /// The badge by its name.
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Webhook => "WEBHOOK",
            Self::App => "APP",
        }
    }

    /// The `author_uid` on messages from the webhook or app with this id.
    pub fn uid(self, id: i64) -> String {
        format!("{}.{id}", self.noun())
    }
}

/// Whether a message's author is a webhook or an app. `None` for people.
pub fn author_kind(uid: &str) -> Option<AuthorKind> {
    match uid.split_once('.')?.0 {
        "webhook" => Some(AuthorKind::Webhook),
        "app" => Some(AuthorKind::App),
        _ => None,
    }
}

/// A webhook as the settings show it. Its URL isn't here: only a hash of it is kept.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct Webhook {
    pub id: WebhookId,
    pub channel: ChannelId,
    pub name: String,
    pub avatar: Option<ImageHash>,
    /// Who made it, or last gave it a new URL. It works for as long as they could still make it.
    pub owner_uid: String,
    pub owner_nickname: String,
    /// Unix seconds.
    pub last_used: Option<i64>,
    /// Why it's paused, for people. `None` while it works.
    pub paused: Option<String>,
}

/// One slash command.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandInfo {
    /// Without the slash (see [`clean_command_name`]).
    pub name: String,
    pub description: String,
}

/// What someone sets for an app.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct AppSetup {
    pub name: String,
    pub avatar: Option<ImageHash>,
    /// The `https://` address that answers its commands.
    pub endpoint: String,
    /// The text channels its commands work in.
    pub channels: Vec<ChannelId>,
    pub commands: Vec<CommandInfo>,
}

/// An app as the settings show it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct App {
    pub id: AppId,
    pub setup: AppSetup,
    /// Who saved it last. Its commands work for as long as they could still set it up.
    pub owner_uid: String,
    pub owner_nickname: String,
    /// Why it's paused, for people. `None` while it works.
    pub paused: Option<String>,
}

/// Everything the integrations settings show: what's in the channels you can see.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Integrations {
    pub webhooks: Vec<Webhook>,
    pub apps: Vec<App>,
    /// The server's site is on, so webhook URLs lead somewhere.
    pub webhooks_available: bool,
    /// The server lets apps have commands.
    pub commands_available: bool,
}

/// A command the message box can offer.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct AppCommand {
    pub app: AppId,
    pub app_name: String,
    /// Those you can see.
    pub channels: Vec<ChannelId>,
    pub name: String,
    pub description: String,
}

/// What everyone needs to know about the webhooks and apps in the channels they can see.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Default)]
pub struct Available {
    pub commands: Vec<AppCommand>,
    /// Pictures by `author_uid`. A webhook or app that's gone, or has none, isn't here.
    pub avatars: Vec<(String, ImageHash)>,
}

/// Changes to webhooks and apps. All need `MANAGE_WEBHOOKS` and to see every channel involved. An
/// avatar the server doesn't have triggers [`crate::ServerMsg::NeedImage`] first. Answered with
/// [`crate::ServerMsg::IntegrationDone`], and then [`crate::ServerMsg::Integrations`] for whoever
/// may see that.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub enum IntegrationAction {
    CreateWebhook {
        channel: ChannelId,
        name: String,
        avatar: Option<ImageHash>,
    },
    UpdateWebhook {
        webhook: WebhookId,
        name: String,
        avatar: Option<ImageHash>,
    },
    /// A new URL. The old one stops working at once, and you become the owner.
    RegenerateWebhook {
        webhook: WebhookId,
    },
    DeleteWebhook {
        webhook: WebhookId,
    },
    /// Adds an app, or changes the one given. You become its owner.
    SaveApp {
        app: Option<AppId>,
        setup: AppSetup,
    },
    /// A new signing secret. The old one stops being used at once, and you become the owner.
    RegenerateApp {
        app: AppId,
    },
    DeleteApp {
        app: AppId,
    },
}

/// A webhook's URL or an app's signing secret. `Debug` leaves it out, so it can't end up in a log.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(transparent)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Whose secret it is.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretFor {
    Webhook(WebhookId),
    App(AppId),
}

/// Trims a command name, drops its slash, and checks it's 1 to [`MAX_COMMAND_NAME`] of `a-z`,
/// `0-9`, `-` and `_`.
pub fn clean_command_name(raw: &str) -> Option<String> {
    let name = raw.trim();
    let name = name.strip_prefix('/').unwrap_or(name).to_ascii_lowercase();
    let ok = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_';
    ((1..=MAX_COMMAND_NAME).contains(&name.len()) && name.bytes().all(ok)).then_some(name)
}

pub fn clean_command_description(raw: &str) -> Option<String> {
    clean_name(raw, MAX_COMMAND_DESCRIPTION)
}

/// Splits `/name the rest` into the name, in lower case, and the rest. `None` if it isn't shaped
/// like a command, such as a path (`/etc/hosts`).
pub fn split_command(text: &str) -> Option<(String, &str)> {
    let text = text.trim();
    let end = text.find(char::is_whitespace).unwrap_or(text.len());
    let word = text[..end].strip_prefix('/')?;
    let name = clean_command_name(word).filter(|_| !word.starts_with('/'))?;
    Some((name, text[end..].trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automated_authors_are_told_from_people() {
        assert_eq!(author_kind(&AuthorKind::Webhook.uid(3)), Some(AuthorKind::Webhook));
        assert_eq!(author_kind(&AuthorKind::App.uid(12)), Some(AuthorKind::App));
        // UIDs are base64url, so none has a dot, even one that starts with the word.
        for uid in ["webhook3", "app", "webhook-3", "Zm9vYmFyYmF6cXV4", ""] {
            assert_eq!(author_kind(uid), None, "{uid}");
        }
    }

    #[test]
    fn commands_are_split_from_their_arguments() {
        assert_eq!(split_command("/deploy"), Some(("deploy".into(), "")));
        assert_eq!(split_command("  /Deploy  api  now "), Some(("deploy".into(), "api  now")));
        assert_eq!(split_command("/note one\ntwo"), Some(("note".into(), "one\ntwo")));
        for text in ["deploy", "/", "/ deploy", "/etc/hosts", "//deploy", "/dépl", "hi /deploy", ""] {
            assert_eq!(split_command(text), None, "{text}");
        }
    }

    #[test]
    fn command_names_are_checked() {
        assert_eq!(clean_command_name(" /Roll_2-d6 ").as_deref(), Some("roll_2-d6"));
        for bad in ["", "/", "two words", "a.b", &"x".repeat(33)] {
            assert_eq!(clean_command_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_secret_stays_out_of_debug_output() {
        let secret = Some((SecretFor::Webhook(1), Secret("hunter2".into())));
        let msg = crate::ServerMsg::IntegrationDone { id: 1, error: None, secret };
        assert!(!format!("{msg:?}").contains("hunter2"));
    }
}
