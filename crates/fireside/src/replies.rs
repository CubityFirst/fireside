//! Replies in the app: which message the composer answers, jumping to the message a reply
//! answers, and paging back through a channel's history until it's loaded. Drawing is in
//! `ui/reply.rs`.
//!
//! A jump to a message further back than what's loaded asks for just the messages around it (from
//! servers with [`SEARCH_SINCE`]; older ones are paged back through). Unless they join onto what's
//! loaded, they take its place, and the channel is *detached* from its newest messages (see
//! [`Server::detached`]) until you page forward to them or go back to them.

use std::collections::HashSet;

use fireside_core::Command;
use fireside_core::dm::MessageId as DmId;
use fireside_proto::integration::author_kind;
use fireside_proto::{ChannelId, ClientMsg, MessageId, Original, SEARCH_SINCE, ServerMsg, TextMessage};
use rune::{Key, KeyEvent, Tx};

use crate::state::{Page, Server, State, Status};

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
    /// Loading a channel's history to reach this message: (server, channel, id).
    jump: Option<(u64, ChannelId, MessageId)>,
    /// If that message is gone, the next one after it will do.
    near: bool,
    /// The page after this message, the newest one loaded in a detached channel, is on its way.
    newer: Option<(u64, ChannelId, MessageId)>,
    /// Going back to the newest messages of this channel, once they arrive.
    latest: Option<(u64, ChannelId)>,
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

/// The message whose row holds the element keyed `key`, if one does.
pub fn row_message(key: &str) -> Option<MessageId> {
    key.strip_prefix("msg-")?.split('/').next()?.parse().ok()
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
        // Its menu may have been open while you were moved to another channel.
        let Some(server) = self.current().filter(|s| s.text_channel == Some(channel)) else { return };
        let Some(m) = server.message(channel, message) else { return };
        // Pinging yourself would do nothing, and nor would pinging a webhook or app.
        let ping = !server.is_my_uid(&m.author_uid) && author_kind(&m.author_uid).is_none();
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
        self.replies.near = false;
        self.jump(channel, message, tx);
    }

    /// As [`Self::jump_to`], or to the next message after it if it's gone.
    pub fn jump_near(&mut self, channel: ChannelId, message: MessageId, tx: &mut Tx) {
        self.replies.near = true;
        self.jump(channel, message, tx);
    }

    /// Which of `list`, which has no gaps, a jump to `target` ends at: that message, or the next
    /// one if that will do and `list` reaches far enough back to be sure which it is.
    fn landing(&self, list: &[TextMessage], target: MessageId, start: bool) -> Option<MessageId> {
        let next = list.iter().map(|m| m.id).find(|id| *id >= target)?;
        let sure = start || list.first().is_some_and(|m| m.id <= target);
        (next == target || (self.replies.near && sure)).then_some(next)
    }

    fn jump(&mut self, channel: ChannelId, message: MessageId, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let id = server.bookmark.id;
        let loaded = server.messages.get(&channel);
        let start = self.replies.start.contains(&(id, channel));
        if let Some(found) = loaded.and_then(|list| self.landing(list, message, start)) {
            self.replies.jump = None;
            self.flash_row(CHAT_SCROLL, row_key(found));
            self.reveal_pending(tx);
            return;
        }
        let (oldest, newest) = (loaded.and_then(|l| l.first()), loaded.and_then(|l| l.last()));
        if server.supports(SEARCH_SINCE) {
            // What's loaded has no gaps, so one that belongs among it is gone.
            if oldest.is_some_and(|o| o.id < message) && newest.is_some_and(|n| n.id > message) {
                return self.jump_failed(id);
            }
            self.replies.jump = Some((id, channel, message));
            self.command(Command::Send { server: id, msg: ClientMsg::FetchHistoryAround { channel, message } });
            return;
        }
        match loaded.map(|l| l.first().map(|m| m.id)) {
            // Its newest messages are on their way: `first_page` goes on from there.
            None => self.replies.jump = Some((id, channel, message)),
            // Ids only grow, so it's further back.
            Some(Some(oldest)) if message < oldest && !self.replies.start.contains(&(id, channel)) => {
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

    /// "Show older" at the top of a detached channel.
    pub fn show_older(&mut self) {
        let Some(server) = self.current() else { return };
        let Some(channel) = server.text_channel else { return };
        let Some(oldest) = server.messages.get(&channel).and_then(|l| l.first()).map(|m| m.id) else { return };
        self.request_older(server.bookmark.id, channel, oldest);
    }

    /// "Show newer" at the end of a detached channel.
    pub fn show_newer(&mut self) {
        let Some(server) = self.current() else { return };
        let Some(channel) = server.text_channel.filter(|c| server.detached.contains_key(c)) else { return };
        let Some(message) = server.messages.get(&channel).and_then(|l| l.last()).map(|m| m.id) else { return };
        let id = server.bookmark.id;
        if self.replies.newer == Some((id, channel, message)) {
            return;
        }
        // Whatever arrives from here on may be missing from the page.
        if let Some(server) = self.current_mut() {
            server.detached.insert(channel, 0);
        }
        self.replies.newer = Some((id, channel, message));
        self.command(Command::Send { server: id, msg: ClientMsg::FetchHistoryAround { channel, message } });
    }

    /// Whether the channel on screen shows older messages, detached from its newest.
    pub fn detached(&self) -> bool {
        self.current().is_some_and(|s| s.text_channel.is_some_and(|c| s.detached.contains_key(&c)))
    }

    /// Whether the oldest message of the channel on screen is loaded.
    pub fn at_start(&self) -> bool {
        let here = self.current().and_then(|s| Some((s.bookmark.id, s.text_channel?)));
        here.is_some_and(|key| self.replies.start.contains(&key))
    }

    /// "Jump to latest", and what sending a message from further back does.
    pub fn show_latest(&mut self) {
        // Offline there's nothing to show in place of what's loaded.
        let Some(server) = self.current_mut().filter(|s| s.status == Status::Online) else { return };
        let Some(channel) = server.text_channel else { return };
        if server.detached.remove(&channel).is_none() {
            return;
        }
        server.messages.remove(&channel);
        let id = server.bookmark.id;
        self.replies.jump = None;
        self.replies.newer = None;
        self.replies.latest = Some((id, channel));
        self.request_history();
        self.mark_read();
    }

    fn flash_row(&mut self, area: &'static str, key: String) {
        self.replies.flash = Some((key.clone(), crate::slow_mode::now_ms() + FLASH_MS));
        self.replies.reveal = Some((area, key));
    }

    /// Goes to a message that's waiting for a moderator, which is on screen.
    pub(crate) fn flash_held(&mut self, message: MessageId, tx: &mut Tx) {
        self.replies.jump = None;
        self.flash_row(CHAT_SCROLL, crate::ui::automod::row_key(message));
        self.reveal_pending(tx);
    }

    /// Scrolls to a message a jump found, now that there's a `Tx` to do it with.
    pub fn reveal_pending(&mut self, tx: &mut Tx) {
        if let Some((area, key)) = self.replies.reveal.take() {
            self.rows.aim(area, key.clone());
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
        for wait in [&mut self.replies.jump, &mut self.replies.newer] {
            wait.take_if(|(s, ..)| *s == server);
        }
        self.replies.latest.take_if(|(s, _)| *s == server);
    }

    /// Before the server at `index` applies `msg`: older pages, and replies whose original was
    /// edited or deleted.
    pub(crate) fn replies_saw(&mut self, index: usize, msg: &ServerMsg) {
        let id = self.servers[index].bookmark.id;
        match msg {
            ServerMsg::History { channel, messages } => {
                self.replies.loading.remove(&(id, *channel));
                self.replies.start.remove(&(id, *channel));
                self.servers[index].detached.remove(channel);
                if self.replies.latest.take_if(|l| *l == (id, *channel)).is_some()
                    && let Some(newest) = messages.last()
                {
                    self.replies.reveal = Some((CHAT_SCROLL, row_key(newest.id)));
                }
                self.first_page(index, *channel, messages);
            }
            // Nothing more comes from a channel that's gone, so don't wait for it.
            ServerMsg::ChannelsUpdated(channels) => {
                self.replies.jump.take_if(|(s, c, _)| *s == id && !channels.iter().any(|left| left.id == *c));
            }
            ServerMsg::HistoryAround { channel, message, messages, start, end } => {
                self.around_page(index, *channel, *message, messages, *start, *end)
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
                let gone = |r: &mut ReplyDraft| r.server == id && r.message == *message;
                self.replies.to.take_if(gone);
                self.voice_drafts.replies().for_each(|r| _ = r.take_if(gone));
            }
            ServerMsg::MessageEdited(edited) => {
                let mut original = Original::of(&edited.author_uid, &edited.author_nickname, &edited.body);
                original.images = original.images.saturating_add(edited.attachments.len() as u8);
                for m in self.servers[index].messages.get_mut(&edited.channel).into_iter().flatten() {
                    if let Some(reply) = m.reply.as_mut().filter(|r| r.to == edited.id) {
                        reply.original = Some(original.clone());
                    }
                }
            }
            _ => {}
        }
    }

    /// The message a jump is paging back to in a channel. `None` for a jump on a server that sends
    /// the messages around one: that waits for its own answer, whatever else arrives.
    fn paging_to(&self, index: usize, channel: ChannelId) -> Option<MessageId> {
        let server = &self.servers[index];
        let here = (server.bookmark.id, channel);
        self.replies.jump.filter(|&(s, c, _)| (s, c) == here && !server.supports(SEARCH_SINCE)).map(|(.., id)| id)
    }

    /// A channel's newest messages arrived, maybe with a jump waiting for them.
    fn first_page(&mut self, index: usize, channel: ChannelId, messages: &[TextMessage]) {
        let Some(target) = self.paging_to(index, channel) else { return };
        let id = self.servers[index].bookmark.id;
        let found = self.landing(messages, target, false);
        match messages.first() {
            _ if let Some(found) = found => {
                self.replies.jump = None;
                if self.on_screen(index, channel) {
                    self.flash_row(CHAT_SCROLL, row_key(found));
                }
            }
            Some(oldest) if target < oldest.id => self.request_older(id, channel, oldest.id),
            _ => {
                self.replies.jump = None;
                self.jump_failed(id);
            }
        }
    }

    fn older_page(
        &mut self,
        index: usize,
        channel: ChannelId,
        before: MessageId,
        messages: &[TextMessage],
        start: bool,
    ) {
        let id = self.servers[index].bookmark.id;
        let key = (id, channel);
        self.replies.loading.remove(&key);
        let target = self.paging_to(index, channel);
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
        let found = target.and_then(|t| self.landing(&self.servers[index].messages[&channel], t, start));
        if self.servers[index].detached.contains_key(&channel) && self.on_screen(index, channel) {
            // Stay where you were, with the older ones above.
            self.replies.reveal = Some((CHAT_SCROLL, row_key(before)));
        }
        let Some(target) = target else { return };
        if let Some(found) = found {
            self.replies.jump = None;
            // Only scroll if you're still looking at that channel.
            if self.on_screen(index, channel) {
                self.flash_row(CHAT_SCROLL, row_key(found));
            }
        } else if start || oldest.is_none_or(|o| o <= target) {
            self.replies.jump = None;
            self.jump_failed(id);
        } else if let Some(oldest) = oldest {
            self.request_older(id, channel, oldest);
        }
    }

    fn on_screen(&self, index: usize, channel: ChannelId) -> bool {
        self.page == Page::Server && self.selected == Some(index) && self.servers[index].text_channel == Some(channel)
    }

    /// The messages around one we asked for: a jump's target, or the newest of a detached channel.
    fn around_page(
        &mut self,
        index: usize,
        channel: ChannelId,
        message: MessageId,
        messages: &[TextMessage],
        start: bool,
        end: bool,
    ) {
        let id = self.servers[index].bookmark.id;
        let asked = Some((id, channel, message));
        let jump = self.replies.jump == asked;
        let newer = self.replies.newer == asked;
        if jump {
            self.replies.jump = None;
        }
        if newer {
            self.replies.newer = None;
        }
        // With nothing after it, the last one is as near as it gets.
        let last = messages.last().filter(|_| self.replies.near && end).map(|m| m.id);
        let found = self.landing(messages, message, start).or(last).filter(|_| jump);
        if jump && found.is_none() {
            // What was on screen stays.
            return self.jump_failed(id);
        }
        let server = &mut self.servers[index];
        // Not asked for any more, or for a channel that has gone since.
        let wanted = jump || (newer && server.detached.contains_key(&channel));
        if !wanted || server.channel(channel).is_none() {
            return;
        }
        let was_oldest = server.messages.get(&channel).and_then(|l| l.first()).map(|m| m.id);
        server.take_page(channel, messages, end);
        let oldest = server.messages.get(&channel).and_then(|l| l.first()).map(|m| m.id);
        if oldest != was_oldest {
            if start {
                self.replies.start.insert((id, channel));
            } else {
                self.replies.start.remove(&(id, channel));
            }
        }
        if !self.on_screen(index, channel) {
            return;
        }
        if let Some(found) = found {
            self.flash_row(CHAT_SCROLL, row_key(found));
        } else {
            self.replies.reveal = Some((CHAT_SCROLL, row_key(message)));
        }
        // Caught up: what arrived meanwhile is in front of you now.
        self.mark_read();
    }
}

impl Server {
    /// Adds a page of a channel's history: onto what's loaded if the two overlap, or in its place.
    /// Either way what's loaded has no gaps. `end` means the page has the channel's newest message.
    fn take_page(&mut self, channel: ChannelId, page: &[TextMessage], end: bool) {
        let list = self.messages.entry(channel).or_default();
        let overlap = match (list.first(), list.last(), page.first(), page.last()) {
            (Some(first), Some(last), Some(from), Some(to)) => from.id <= last.id && to.id >= first.id,
            _ => false,
        };
        // A newer message than this has arrived that isn't loaded.
        let missed = self.detached.get(&channel).copied();
        if overlap {
            let (first, last) = (list[0].id, list[list.len() - 1].id);
            list.splice(0..0, page.iter().filter(|m| m.id < first).cloned());
            list.extend(page.iter().filter(|m| m.id > last).cloned());
        } else if !page.is_empty() {
            *list = page.to_vec();
        }
        let newest = list.last().map_or(0, |m| m.id);
        if (overlap && missed.is_none()) || (end && missed.unwrap_or(0) <= newest) {
            self.detached.remove(&channel);
        } else {
            self.detached.insert(channel, missed.unwrap_or(0));
        }
    }

    /// Adds a message that was just sent to what's loaded of its channel, in its place: two sent
    /// at once can arrive the other way round, and one can arrive both by itself and in a page.
    pub(crate) fn take_message(&mut self, message: TextMessage) {
        if let Some(missed) = self.detached.get_mut(&message.channel) {
            *missed = message.id.max(*missed);
        } else if let Some(list) = self.messages.get_mut(&message.channel)
            && let Err(at) = list.binary_search_by_key(&message.id, |m| m.id)
        {
            list.insert(at, message);
        }
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::ServerEvent;
    use fireside_core::store::{Bookmark, Settings};
    use fireside_proto::Reply;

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
            attachments: Vec::new(),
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
        s.servers[0].session = Some(1);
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

    // -----------------------------------------------------------------------------------------
    // Jumping far back, and the way forward again

    /// Channel 1 on screen with messages 100 to 110, on a server that sends pages around a
    /// message. Also what the app asks it for.
    fn far(around: bool) -> (State, impl FnMut() -> Vec<ClientMsg>) {
        let mut s = state();
        let server = &mut s.servers[0];
        server.protocol = if around { fireside_proto::PROTOCOL_VERSION } else { SEARCH_SINCE - 1 };
        server.status = crate::state::Status::Online;
        server.channels = vec![fireside_proto::Channel {
            id: 1,
            name: "general".into(),
            kind: fireside_proto::ChannelKind::Text,
            position: 0,
            voice: Default::default(),
            topic: String::new(),
            category: None,
            slow_mode_secs: 0,
            overwrites: Vec::new(),
        }];
        let mut someone = crate::offline_state();
        crate::members(&mut someone);
        let me = fireside_proto::UserInfo { uid: "me".into(), ..someone.servers[0].users[0].clone() };
        server.session = Some(me.session);
        server.roles = someone.servers[0].roles.clone();
        server.users = vec![me];
        apply(&mut s, ServerMsg::History { channel: 1, messages: page(100..=110) });
        let read = fireside_proto::ChannelRead { channel: 1, latest: 110, read: 110, ..Default::default() };
        apply(&mut s, ServerMsg::ReadState(vec![read]));
        let (core, mut rx) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        let sent = move || {
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter_map(|c| match c {
                    Command::Send { msg, .. } => Some(msg),
                    _ => None,
                })
                .collect()
        };
        (s, sent)
    }

    fn page(ids: std::ops::RangeInclusive<MessageId>) -> Vec<TextMessage> {
        ids.map(|id| message(id, None)).collect()
    }

    fn around(s: &mut State, message: MessageId, ids: std::ops::RangeInclusive<MessageId>, start: bool, end: bool) {
        apply(s, ServerMsg::HistoryAround { channel: 1, message, messages: page(ids), start, end });
    }

    fn jump(s: &mut State, message: MessageId) {
        s.jump_to(1, message, &mut Tx::default());
    }

    #[test]
    fn a_far_jump_shows_its_page_until_you_page_back_to_the_latest() {
        let (mut s, mut sent) = far(true);
        jump(&mut s, 20);
        assert_eq!(sent(), [ClientMsg::FetchHistoryAround { channel: 1, message: 20 }]);
        around(&mut s, 20, 15..=25, false, false);
        assert_eq!(ids(&s), (15..=25).collect::<Vec<_>>());
        assert!(s.detached());
        assert_eq!(s.replies.flash.as_ref().map(|(k, _)| k.as_str()), Some("msg-20"));

        // One sent now doesn't join on: there's a gap before it. It's unread instead.
        apply(&mut s, ServerMsg::Text(message(111, None)));
        assert_eq!(s.servers[0].messages[&1].last().unwrap().id, 25);
        assert!(s.servers[0].reads.is_unread(1));
        s.mark_read();
        assert!(s.servers[0].reads.is_unread(1), "still not seen");

        s.show_newer();
        s.show_newer();
        assert_eq!(sent(), [ClientMsg::FetchHistoryAround { channel: 1, message: 25 }], "asked for once");
        around(&mut s, 25, 20..=30, false, false);
        assert_eq!(ids(&s), (15..=30).collect::<Vec<_>>());
        assert!(s.detached());
        // The last page, but another message arrives before it does.
        s.show_newer();
        apply(&mut s, ServerMsg::Text(message(112, None)));
        around(&mut s, 30, 25..=111, false, true);
        assert!(s.detached(), "112 is still missing");
        s.show_newer();
        around(&mut s, 111, 100..=112, false, true);
        assert!(!s.detached());
        assert!(!s.servers[0].reads.is_unread(1));
        assert_eq!(ids(&s), (15..=112).collect::<Vec<_>>());
        apply(&mut s, ServerMsg::Text(message(113, None)));
        assert_eq!(s.servers[0].messages[&1].last().unwrap().id, 113, "live again");
    }

    #[test]
    fn a_near_jump_joins_onto_whats_loaded() {
        let (mut s, mut sent) = far(true);
        jump(&mut s, 95);
        around(&mut s, 95, 90..=101, true, false);
        assert_eq!(ids(&s), (90..=110).collect::<Vec<_>>());
        assert!(!s.detached());
        assert!(s.at_start());
        sent();
        // It's loaded now; and one that would have been among them is gone.
        jump(&mut s, 92);
        s.servers[0].messages.get_mut(&1).unwrap().retain(|m| m.id != 93);
        s.servers[0].notice = None;
        jump(&mut s, 93);
        assert_eq!(sent(), []);
        assert!(s.servers[0].notice.is_some());
    }

    #[test]
    fn a_jump_to_nothing_leaves_the_view_alone() {
        let (mut s, _) = far(true);
        jump(&mut s, 20);
        around(&mut s, 20, 15..=19, false, false);
        assert_eq!(ids(&s), (100..=110).collect::<Vec<_>>());
        assert!(!s.detached());
        assert!(s.servers[0].notice.is_some());
        // Pages nobody is waiting for any more.
        around(&mut s, 20, 15..=25, false, false);
        around(&mut s, 7, 5..=9, true, false);
        assert_eq!(ids(&s), (100..=110).collect::<Vec<_>>());
    }

    #[test]
    fn going_back_to_the_latest_fetches_it() {
        let (mut s, mut sent) = far(true);
        jump(&mut s, 20);
        around(&mut s, 20, 15..=25, false, false);
        sent();
        s.show_latest();
        assert_eq!(sent(), [ClientMsg::FetchHistory { channel: 1 }]);
        assert!(!s.detached());
        // Arriving before the page does; it's in the page.
        apply(&mut s, ServerMsg::Text(message(111, None)));
        apply(&mut s, ServerMsg::History { channel: 1, messages: page(100..=111) });
        assert_eq!(ids(&s), (100..=111).collect::<Vec<_>>());
        assert_eq!(s.replies.reveal, Some((CHAT_SCROLL, "msg-111".to_owned())));

        // So does sending something, and leaving the channel.
        jump(&mut s, 20);
        around(&mut s, 20, 15..=25, false, false);
        sent();
        s.draft = rune::TextEdit::new("hello");
        s.submit_draft(None);
        let sent_now = sent();
        assert!(matches!(sent_now[0], ClientMsg::SendText { .. }), "{sent_now:?}");
        assert_eq!(sent_now[1], ClientMsg::FetchHistory { channel: 1 });
        apply(&mut s, ServerMsg::History { channel: 1, messages: page(100..=112) });
        jump(&mut s, 20);
        around(&mut s, 20, 15..=25, false, false);
        sent();
        s.select_text_channel(1);
        assert_eq!(sent(), [ClientMsg::FetchHistory { channel: 1 }]);
    }

    #[test]
    fn offline_older_messages_stay_as_nothing_can_replace_them() {
        let (mut s, mut sent) = far(true);
        jump(&mut s, 20);
        around(&mut s, 20, 15..=25, false, false);
        sent();
        let lost = ServerEvent::Disconnected { reason: "lost".into() };
        s.apply(fireside_core::Event::Server { server: 1, event: lost });
        s.show_latest();
        s.select_text_channel(1);
        assert_eq!(ids(&s), (15..=25).collect::<Vec<_>>());
        assert!(s.detached());
        assert_eq!(sent(), []);
    }

    #[test]
    fn older_servers_are_paged_back_through() {
        let (mut s, mut sent) = far(false);
        jump(&mut s, 20);
        assert_eq!(sent(), [ClientMsg::FetchHistoryBefore { channel: 1, before: 100 }]);
    }

    /// Opening a link to a channel that wasn't opened yet, on a server that can only be paged back
    /// through: the jump waits for the channel's newest messages and goes on from there.
    #[test]
    fn older_servers_find_a_message_in_a_channel_that_isnt_loaded() {
        let opened = |message| {
            let (mut s, mut sent) = far(false);
            s.servers[0].messages.clear();
            s.open_message(0, 1, message, &mut Tx::default());
            assert_eq!(s.servers[0].notice, None, "not missing yet");
            s.request_history();
            sent();
            (s, sent)
        };
        let history = |s: &mut State, messages| apply(s, ServerMsg::History { channel: 1, messages });
        let before = |s: &mut State, before, messages, start| {
            apply(s, ServerMsg::HistoryBefore { channel: 1, before, messages, start })
        };

        // Among the newest.
        let (mut s, mut sent) = opened(105);
        history(&mut s, page(100..=110));
        assert_eq!(s.replies.flash.as_ref().map(|(k, _)| k.as_str()), Some("msg-105"));
        assert_eq!((s.replies.jump, sent()), (None, vec![]));

        // Two pages back.
        let (mut s, mut sent) = opened(85);
        history(&mut s, page(100..=110));
        assert_eq!(sent(), [ClientMsg::FetchHistoryBefore { channel: 1, before: 100 }]);
        before(&mut s, 100, page(90..=99), false);
        assert_eq!(sent(), [ClientMsg::FetchHistoryBefore { channel: 1, before: 90 }]);
        before(&mut s, 90, page(80..=89), false);
        assert_eq!(s.replies.flash.as_ref().map(|(k, _)| k.as_str()), Some("msg-85"));
        assert_eq!((s.replies.jump, sent()), (None, vec![]));

        // Not there: an empty channel, newer than everything, a gap, and further back than the start.
        for (target, messages) in
            [(5, vec![]), (200, page(100..=110)), (105, page(100..=110).into_iter().filter(|m| m.id != 105).collect())]
        {
            let (mut s, mut sent) = opened(target);
            history(&mut s, messages);
            assert!(s.servers[0].notice.is_some(), "{target}");
            assert_eq!((s.replies.jump, sent()), (None, vec![]));
        }
        let (mut s, mut sent) = opened(5);
        history(&mut s, page(100..=110));
        sent();
        before(&mut s, 100, vec![], true);
        assert!(s.servers[0].notice.is_some());
        assert_eq!((s.replies.jump, sent()), (None, vec![]));

        // The channel goes away before its messages come.
        let (mut s, _) = opened(5);
        apply(&mut s, ServerMsg::ChannelsUpdated(Vec::new()));
        assert_eq!(s.replies.jump, None);
    }

    #[test]
    fn an_older_page_leaves_a_jump_to_somewhere_else_waiting() {
        for (messages, start) in [(page(10..=14), false), (vec![], true)] {
            let (mut s, mut sent) = far(true);
            jump(&mut s, 20);
            around(&mut s, 20, 15..=25, false, false);
            s.show_older();
            jump(&mut s, 60);
            sent();
            s.replies.flash = None;
            apply(&mut s, ServerMsg::HistoryBefore { channel: 1, before: 15, messages, start });
            assert_eq!(s.servers[0].notice, None);
            assert_eq!(sent(), [], "no paging back for it either");
            around(&mut s, 60, 55..=65, false, false);
            assert_eq!(ids(&s), (55..=65).collect::<Vec<_>>());
            assert_eq!(s.replies.flash.as_ref().map(|(k, _)| k.as_str()), Some("msg-60"));
        }
    }

    /// Up in the empty message box is for your latest message, which isn't what's showing.
    #[test]
    fn up_doesnt_edit_an_old_message_from_a_jump() {
        let mine = |id| TextMessage { author_uid: "me".into(), ..message(id, None) };
        let up = KeyEvent { key: Key::Up, mods: Default::default() };
        let (mut s, _) = far(true);
        apply(&mut s, ServerMsg::Text(mine(111)));
        jump(&mut s, 20);
        let messages = vec![message(19, None), mine(20)];
        apply(&mut s, ServerMsg::HistoryAround { channel: 1, message: 20, messages, start: false, end: false });
        assert!(s.detached());
        assert!(!s.edit_last_message(&up, &mut Tx::default()));
        assert!(!s.is_editing(1, 20));
        // By the message's own Edit it still can be.
        s.start_editing(1, 20, &mut Tx::default());
        assert!(s.is_editing(1, 20));
        s.stop_editing();
        s.show_latest();
        apply(&mut s, ServerMsg::History { channel: 1, messages: vec![message(110, None), mine(111)] });
        assert!(s.edit_last_message(&up, &mut Tx::default()));
        assert!(s.is_editing(1, 111));
    }

    #[test]
    fn messages_that_cross_end_up_in_order() {
        let (mut s, _) = far(true);
        for id in [112, 111, 112] {
            apply(&mut s, ServerMsg::Text(message(id, None)));
        }
        assert_eq!(ids(&s), (100..=112).collect::<Vec<_>>());
    }
}
