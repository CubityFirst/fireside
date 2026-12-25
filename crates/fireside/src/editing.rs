//! Editing your own chat messages in place, as on Discord: the pencil on a message, "Edit
//! message" in its menu, or Up in an empty message box for your latest one. Enter saves, Escape
//! cancels, and saving it empty asks to delete it instead.

use fireside_core::Command;
use fireside_proto::{ChannelId, ClientMsg, MAX_TEXT_LEN, MessageId, Permissions, TextMessage};
use rune::{Key, KeyEvent, TextEdit, Tx};

use crate::compose;
use crate::state::{Server, State, Status};
use crate::ui::emoji_picker::COMPOSER;

/// Key of the field a message is edited in.
pub const FIELD: &str = "chat/edit";

/// The message being edited, if any, and its text so far.
pub struct Editing {
    /// (server bookmark id, channel, message).
    pub target: Option<(u64, ChannelId, MessageId)>,
    pub field: TextEdit,
    /// The text it opened with, links to channels by id. Saved as it is, nothing changes, even if
    /// one of its emoji was renamed meanwhile (the old `:name:` would no longer be that emoji).
    pub opened: String,
}

impl Default for Editing {
    fn default() -> Self {
        Self { target: None, field: TextEdit::new(""), opened: String::new() }
    }
}

/// The protocol version that added editing; older servers can't.
pub const SINCE: u32 = 19;

impl Server {
    /// May you edit this message? Only your own, only while you may send messages in its channel,
    /// and only on a server new enough to edit.
    pub fn can_edit(&self, message: &TextMessage) -> bool {
        self.supports(SINCE)
            && self.is_my_uid(&message.author_uid)
            && self.can_in(message.channel, Permissions::SEND_MESSAGES)
    }

    /// Your latest message in `channel`, if you may edit it.
    fn my_last_message(&self, channel: ChannelId) -> Option<&TextMessage> {
        let mine = self.messages.get(&channel)?.iter().rev().find(|m| self.is_my_uid(&m.author_uid))?;
        self.can_edit(mine).then_some(mine)
    }
}

impl State {
    /// Whether `message` in `channel` of the server on screen is being edited.
    pub fn is_editing(&self, channel: ChannelId, message: MessageId) -> bool {
        self.current().is_some_and(|s| self.edit.target == Some((s.bookmark.id, channel, message)))
    }

    /// Opens the editor on one of your messages in the server on screen, in place of its text.
    pub fn start_editing(&mut self, channel: ChannelId, message: MessageId, tx: &mut Tx) {
        // Its menu may have been open while you were moved to another channel.
        let Some(server) = self.current().filter(|s| s.text_channel == Some(channel)) else { return };
        let Some(m) = server.message(channel, message).filter(|m| server.can_edit(m)) else { return };
        // The server's emoji as `:name:`, as they were typed.
        let text = fireside_proto::emoji::untag(&m.body, crate::ui::custom_emoji::of(self, server.bookmark.id));
        let field = server.links().field(&text);
        self.edit = Editing { target: Some((server.bookmark.id, channel, message)), field, opened: text };
        tx.focus(FIELD, false);
        let row = crate::replies::row_key(message);
        self.rows.aim(crate::replies::CHAT_SCROLL, row.clone());
        tx.scroll_into_view(row);
    }

    /// Up in the empty message box edits your latest message in the channel, if it's the last
    /// thing you sent there and you may edit it. True when it did. Not while older messages are
    /// showing: the latest of those isn't your latest.
    pub fn edit_last_message(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        let m = event.mods;
        if event.key != Key::Up || m.ctrl || m.alt || m.shift || m.logo || m.cmd || !self.draft.text.is_empty() {
            return false;
        }
        if self.detached() {
            return false;
        }
        let Some(server) = self.current() else { return false };
        let Some(channel) = server.text_channel else { return false };
        let Some(message) = server.my_last_message(channel).map(|m| m.id) else { return false };
        self.start_editing(channel, message, tx);
        true
    }

    /// Closes the editor without saving and goes back to the message box.
    pub fn cancel_edit(&mut self, tx: &mut Tx) {
        self.stop_editing();
        tx.focus(COMPOSER, false);
    }

    /// Forgets the edit in progress.
    pub fn stop_editing(&mut self) {
        self.edit = Editing::default();
    }

    /// Keys in the edit field before it sees them: Escape cancels.
    pub fn edit_key(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        if event.key == Key::Escape {
            self.cancel_edit(tx);
            return true;
        }
        false
    }

    /// Sends the edited text. Unchanged, it just closes; emptied, it asks to delete the message.
    pub fn save_edit(&mut self, tx: &mut Tx) {
        let Some((server_id, channel, id)) = self.edit.target else { return };
        let custom = crate::ui::custom_emoji::current(self);
        let Some(server) = self.current().filter(|s| s.bookmark.id == server_id) else { return };
        let links = server.links();
        let body = crate::ui::emoji::replace_shortcodes(links.message(&self.edit.field).trim(), |name| {
            crate::ui::custom_emoji::find(custom, name).is_some()
        });
        let Some(message) = server.message(channel, id) else {
            self.cancel_edit(tx);
            return;
        };
        // One with files can do without text.
        if body.is_empty() && message.attachments.is_empty() {
            self.cancel_edit(tx);
            self.request_delete_message(channel, id, false);
            return;
        }
        let untagged = fireside_proto::emoji::untag(&message.body, crate::ui::custom_emoji::of(self, server_id));
        if links.typed(&self.edit.field) == self.edit.opened || body == untagged {
            self.cancel_edit(tx);
            return;
        }
        if server.status != Status::Online {
            return;
        }
        if body.len() > MAX_TEXT_LEN {
            if let Some(server) = self.current_mut() {
                server.notice = Some(format!("That message is too long (over {MAX_TEXT_LEN} bytes)."));
            }
            return;
        }
        let people: Vec<compose::Person> =
            server.people().into_iter().map(|u| compose::Person { uid: &u.uid, nickname: &u.nickname }).collect();
        let roles: Vec<compose::RoleName> =
            server.mentionable_roles().into_iter().map(|r| compose::RoleName { id: r.id, name: &r.name }).collect();
        let me = server.me().map(|u| u.uid.as_str());
        let before = compose::Pings { uids: message.pings.clone(), roles: message.role_pings.clone() };
        let pings = compose::resolve_edit(&body, &people, &roles, me, &before);
        let msg = ClientMsg::EditMessage { channel, message: id, body, pings: pings.uids, role_pings: pings.roles };
        self.command(Command::Send { server: server_id, msg });
        self.cancel_edit(tx);
    }
}
