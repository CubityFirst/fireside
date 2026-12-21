//! Replies in the app: which message the composer answers, jumping to the message a reply
//! answers, and paging back through a channel's history until it's loaded. Drawing is in
//! `ui/reply.rs`.

use std::collections::HashSet;

use fireside_core::Command;
use fireside_core::dm::MessageId as DmId;
use fireside_proto::{ChannelId, ClientMsg, MessageId, Original, ServerMsg};
use rune::{Key, KeyEvent, Tx};

use crate::state::{Page, State};

/// The protocol version servers store replies from. Older ones don't offer Reply.
pub const SINCE: u32 = 17;
/// How long the message you jumped to stays highlighted.
pub const FLASH_MS: i64 = 2_000;
/// The scroll areas messages sit in, for scrolling one into view.
pub const CHAT_SCROLL: &str = "chat/messages";
pub const DM_SCROLL: &str = "dms/messages";

/// A channel message the composer answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyDraft {
    /// Bookmark id of its server.
    pub server: u64,
    pub channel: ChannelId,
    pub message: MessageId,
    /// Ping its author when sending, like Discord's "@ ON".
    pub ping: bool,
}

#[derive(Default)]
pub struct Replies {
    /// The channel message being answered. Only shown (and sent) while its channel is open.
    pub to: Option<ReplyDraft>,
    /// The direct message being answered: the peer's UID and the message.
    pub dm: Option<(String, DmId)>,
    /// The direct message under the pointer, which shows its Reply button.
    pub dm_hovered: Option<DmId>,
    /// Paging back through a channel's history to reach this message: (server, channel, id).
    jump: Option<(u64, ChannelId, MessageId)>,
    /// Channels with an older page on its way, by (server, channel).
    loading: HashSet<(u64, ChannelId)>,
    /// Channels whose oldest message is loaded.
    start: HashSet<(u64, ChannelId)>,
    /// The row key of the message just jumped to, highlighted until this Unix millisecond.
    pub flash: Option<(String, i64)>,
    /// A row to scroll into view at the next chance: (scroll area, row key).
    reveal: Option<(&'static str, String)>,
}

/// Key of a channel message's row.
pub fn row_key(id: MessageId) -> String {
    format!("msg-{id}")
}

/// Key of a direct message's row.
pub fn dm_row_key(id: &DmId) -> String {
    format!("dms/msg-{}", id.iter().map(|b| format!("{b:02x}")).collect::<String>())
}

impl Replies {
    /// The highlight on row `key`, if it's still lit at `now` (Unix milliseconds).
    pub fn flashing(&self, key: &str, now: i64) -> bool {
        self.flash.as_ref().is_some_and(|(k, until)| k == key && now < *until)
    }
}

impl State {
    /// The reply being written in the channel on screen.
    pub fn current_reply(&self) -> Option<&ReplyDraft> {
        let server = self.current()?;
        // Only while its original is loaded, so the bar shows exactly when a reply would be sent.
        self.replies.to.as_ref().filter(|r| {
            r.server == server.bookmark.id
                && Some(r.channel) == server.text_channel
                && server.message(r.channel, r.message).is_some()
        })
    }

    /// Reply on a channel message's hover bar or menu.
    pub fn reply_to(&mut self, channel: ChannelId, message: MessageId, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let Some(m) = server.message(channel, message) else { return };
        // Pinging yourself would do nothing.
        let ping = !server.is_my_uid(&m.author_uid);
        self.replies.to = Some(ReplyDraft { server: server.bookmark.id, channel, message, ping });
        tx.focus(crate::ui::emoji_picker::COMPOSER, false);
    }

    pub fn cancel_reply(&mut self) {
        self.replies.to = None;
    }

    pub fn toggle_reply_ping(&mut self) {
        if let Some(r) = &mut self.replies.to {
            r.ping = !r.ping;
        }
    }

    /// Escape in the message box drops the reply, once nothing else wanted the key.
    pub fn reply_key(&mut self, event: &KeyEvent) -> bool {
        if event.key == Key::Escape && self.current_reply().is_some() {
            self.cancel_reply();
            return true;
        }
        false
    }

    /// What to send with the draft: the message it answers, and whose UID to add to its pings.
    /// Clears this channel's reply, even one hidden because its original isn't loaded, so it can't
    /// come back once it is.
    pub fn take_reply(&mut self) -> (Option<MessageId>, Option<String>) {
        let shown = self.current_reply().cloned();
        let here = self.current().map(|s| (s.bookmark.id, s.text_channel));
        if self.replies.to.as_ref().is_some_and(|r| here == Some((r.server, Some(r.channel)))) {
            self.replies.to = None;
        }
        let Some(r) = shown else { return (None, None) };
        let author = self.current().and_then(|s| s.message(r.channel, r.message)).map(|m| m.author_uid.clone());
        (Some(r.message), author.filter(|_| r.ping))
    }

    /// The preview over a reply was clicked: show the original, loading older history until it's
    /// there.
    pub fn jump_to(&mut self, channel: ChannelId, message: MessageId, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let id = server.bookmark.id;
        let loaded = server.messages.get(&channel);
        if loaded.is_some_and(|list| list.iter().any(|m| m.id == message)) {
            self.replies.jump = None;
            self.flash_row(CHAT_SCROLL, row_key(message));
            self.reveal_pending(tx);
            return;
        }
        match loaded.and_then(|list| list.first()).map(|m| m.id) {
            // Ids only grow, so it's further back.
            Some(oldest) if message < oldest && !self.replies.start.contains(&(id, channel)) => {
                self.replies.jump = Some((id, channel, message));
                self.request_older(id, channel, oldest);
            }
            _ => self.jump_failed(id),
        }
    }

    fn jump_failed(&mut self, server: u64) {
        if let Some(s) = self.servers.iter_mut().find(|s| s.bookmark.id == server) {
            s.notice = Some("That message isn't in this channel any more.".into());
        }
    }

    fn request_older(&mut self, server: u64, channel: ChannelId, before: MessageId) {
        if self.replies.loading.insert((server, channel)) {
            self.command(Command::Send { server, msg: ClientMsg::FetchHistoryBefore { channel, before } });
        }
    }

    fn flash_row(&mut self, area: &'static str, key: String) {
        self.replies.flash = Some((key.clone(), crate::slow_mode::now_ms() + FLASH_MS));
        self.replies.reveal = Some((area, key));
    }

    /// Scrolls to a message a jump found, now that there's a `Tx` to do it with.
    pub fn reveal_pending(&mut self, tx: &mut Tx) {
        if let Some((area, key)) = self.replies.reveal.take() {
            tx.scroll_center_in(area, key);
        }
    }

    /// Reply on a direct message.
    pub fn dm_reply_to(&mut self, message: DmId, tx: &mut Tx) {
        let Some(peer) = self.dms.selected.clone() else { return };
        self.replies.dm = Some((peer, message));
        tx.focus("dms/composer", false);
    }

    /// The direct message the DM composer answers, if it's in the open conversation.
    pub fn current_dm_reply(&self) -> Option<DmId> {
        let (peer, id) = self.replies.dm.as_ref()?;
        (self.dms.selected.as_ref() == Some(peer)).then_some(*id)
    }

    pub fn cancel_dm_reply(&mut self) {
        self.replies.dm = None;
    }

    /// Escape in the DM box drops the reply.
    pub fn dm_reply_key(&mut self, event: &KeyEvent) -> bool {
        if event.key == Key::Escape && self.current_dm_reply().is_some() {
            self.cancel_dm_reply();
            return true;
        }
        false
    }

    /// The preview over a direct message reply was clicked. Direct messages are all on this
    /// device, so the original is here or nowhere.
    pub fn dm_jump_to(&mut self, message: DmId, tx: &mut Tx) {
        let here = self.dms.current().is_some_and(|c| c.messages.iter().any(|m| m.id == message));
        if here {
            self.flash_row(DM_SCROLL, dm_row_key(&message));
            self.reveal_pending(tx);
        }
    }

    pub fn hover_dm(&mut self, message: DmId, inside: bool) {
        if inside {
            self.replies.dm_hovered = Some(message);
        } else if self.replies.dm_hovered == Some(message) {
            self.replies.dm_hovered = None;
        }
    }

    /// A server (re)connected or went away: its pages and jumps are over.
    pub(crate) fn replies_reset(&mut self, server: u64) {
        self.replies.loading.retain(|(s, _)| *s != server);
        self.replies.start.retain(|(s, _)| *s != server);
        if self.replies.jump.is_some_and(|(s, ..)| s == server) {
            self.replies.jump = None;
        }
    }

    /// Before the server at `index` applies `msg`: older pages, and replies whose original was
    /// edited or deleted.
    pub(crate) fn replies_saw(&mut self, index: usize, msg: &ServerMsg) {
        let id = self.servers[index].bookmark.id;
        match msg {
            ServerMsg::History { channel, .. } => {
                self.replies.loading.remove(&(id, *channel));
                self.replies.start.remove(&(id, *channel));
            }
            ServerMsg::HistoryBefore { channel, before, messages, start } => {
                self.older_page(index, *channel, *before, messages, *start)
            }
            ServerMsg::MessageDeleted { channel, message } => {
                for m in self.servers[index].messages.get_mut(channel).into_iter().flatten() {
                    if let Some(reply) = m.reply.as_mut().filter(|r| r.to == *message) {
                        reply.original = None;
                    }
                }
                if self.replies.to.as_ref().is_some_and(|r| r.server == id && r.message == *message) {
                    self.replies.to = None;
                }
            }
            ServerMsg::MessageEdited(edited) => {
                for m in self.servers[index].messages.get_mut(&edited.channel).into_iter().flatten() {
                    if let Some(reply) = m.reply.as_mut().filter(|r| r.to == edited.id) {
                        reply.original = Some(Original::of(&edited.author_uid, &edited.author_nickname, &edited.body));
                    }
                }
            }
            _ => {}
        }
    }

    fn older_page(
        &mut self,
        index: usize,
        channel: ChannelId,
        before: MessageId,
        messages: &[fireside_proto::TextMessage],
        start: bool,
    ) {
        let id = self.servers[index].bookmark.id;
        let key = (id, channel);
        self.replies.loading.remove(&key);
        let Some(list) = self.servers[index].messages.get_mut(&channel) else { return };
        // Only a page that joins onto what's loaded: history may have been fetched again since.
        if list.first().map(|m| m.id) != Some(before) {
            return;
        }
        if start {
            self.replies.start.insert(key);
        }
        list.splice(0..0, messages.iter().filter(|m| m.id < before).cloned());
        let oldest = list.first().map(|m| m.id);
        let Some((_, _, target)) = self.replies.jump.filter(|&(s, c, _)| (s, c) == key) else { return };
        if list.iter().any(|m| m.id == target) {
            self.replies.jump = None;
            // Only scroll if you're still looking at that channel.
            let on_screen = self.page == Page::Server
                && self.selected == Some(index)
                && self.servers[index].text_channel == Some(channel);
            if on_screen {
                self.flash_row(CHAT_SCROLL, row_key(target));
            }
        } else if start || oldest.is_none_or(|o| o <= target) {
            self.replies.jump = None;
            self.jump_failed(id);
        } else if let Some(oldest) = oldest {
            self.request_older(id, channel, oldest);
        }
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::ServerEvent;
    use fireside_core::store::{Bookmark, Settings};
    use fireside_proto::{Reply, TextMessage};

    use super::*;
    use crate::state::Server;

    fn message(id: MessageId, reply: Option<Reply>) -> TextMessage {
        TextMessage {
            id,
            channel: 1,
            author_uid: "them".into(),
            author_nickname: "them".into(),
            body: format!("m{id}"),
            sent_at: 0,
            pings: Vec::new(),
            mass: None,
            role_pings: Vec::new(),
            reply,
            edited_at: None,
            pinned: None,
            reactions: Vec::new(),
        }
    }

    fn state() -> State {
        let me = fireside_core::IdentitySummary {
            uid: "me".into(),
            nickname: "me".into(),
            security_level: 8,
            avatar: None,
            profile: Default::default(),
        };
        let mut s = State::new(me, Vec::new(), Settings::default(), None, None, None);
        let bookmark = Bookmark { id: 1, name: "a".into(), address: "a.example:7710".into(), fingerprint: None };
        s.servers.push(Server::new(bookmark));
        s.selected = Some(0);
        s.page = Page::Server;
        s.servers[0].text_channel = Some(1);
        s
    }

    fn apply(s: &mut State, msg: ServerMsg) {
        s.apply(fireside_core::Event::Server { server: 1, event: ServerEvent::Message(msg) });
    }

    fn ids(s: &State) -> Vec<MessageId> {
        s.servers[0].messages[&1].iter().map(|m| m.id).collect()
    }

    #[test]
    fn older_pages_join_on_and_end_a_jump() {
        let mut s = state();
        apply(&mut s, ServerMsg::History { channel: 1, messages: vec![message(10, None), message(11, None)] });
        s.replies.jump = Some((1, 1, 3));
        // A page that doesn't join onto the loaded messages is ignored.
        apply(
            &mut s,
            ServerMsg::HistoryBefore { channel: 1, before: 11, messages: vec![message(4, None)], start: true },
        );
        assert_eq!(ids(&s), [10, 11]);
        assert!(s.replies.start.is_empty(), "a stale page doesn't say where history starts");
        apply(
            &mut s,
            ServerMsg::HistoryBefore { channel: 1, before: 10, messages: vec![message(5, None)], start: false },
        );
        assert_eq!(ids(&s), [5, 10, 11]);
        assert!(s.replies.jump.is_some(), "still looking");
        apply(
            &mut s,
            ServerMsg::HistoryBefore {
                channel: 1,
                before: 5,
                messages: vec![message(3, None), message(4, None)],
                start: true,
            },
        );
        assert_eq!(ids(&s), [3, 4, 5, 10, 11]);
        assert_eq!(s.replies.jump, None);
        assert_eq!(s.replies.flash.as_ref().map(|(k, _)| k.as_str()), Some("msg-3"));
        assert_eq!(s.replies.reveal, Some((CHAT_SCROLL, "msg-3".to_owned())));
    }

    #[test]
    fn deleting_an_original_empties_its_previews_and_the_draft() {
        let mut s = state();
        let original = Original::of("them", "them", "m1");
        let reply = Reply { to: 1, original: Some(original) };
        apply(&mut s, ServerMsg::History { channel: 1, messages: vec![message(1, None), message(2, Some(reply))] });
        s.replies.to = Some(ReplyDraft { server: 1, channel: 1, message: 1, ping: true });
        assert_eq!(s.take_reply(), (Some(1), Some("them".into())));
        s.replies.to = Some(ReplyDraft { server: 1, channel: 1, message: 1, ping: false });
        apply(&mut s, ServerMsg::MessageDeleted { channel: 1, message: 1 });
        assert_eq!(s.servers[0].messages[&1][0].reply, Some(Reply { to: 1, original: None }));
        assert_eq!(s.replies.to, None);
    }

    #[test]
    fn editing_an_original_updates_its_previews() {
        let mut s = state();
        let reply = Reply { to: 1, original: Some(Original::of("them", "them", "m1")) };
        apply(&mut s, ServerMsg::History { channel: 1, messages: vec![message(1, None), message(2, Some(reply))] });
        apply(
            &mut s,
            ServerMsg::MessageEdited(TextMessage { body: "fixed".into(), edited_at: Some(5), ..message(1, None) }),
        );
        let preview = Original::of("them", "them", "fixed");
        assert_eq!(s.servers[0].messages[&1][1].reply, Some(Reply { to: 1, original: Some(preview) }));
    }

    #[test]
    fn sending_drops_a_reply_whose_original_isnt_loaded() {
        let mut s = state();
        apply(&mut s, ServerMsg::History { channel: 1, messages: vec![message(10, None)] });
        s.replies.to = Some(ReplyDraft { server: 1, channel: 1, message: 3, ping: true });
        assert_eq!(s.current_reply(), None, "no bar without the original");
        assert_eq!(s.take_reply(), (None, None));
        assert_eq!(s.replies.to, None, "and it doesn't come back when the original loads");
    }
}
