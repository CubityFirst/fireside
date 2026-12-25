//! What's unread on each server: counting it, saying what you've read, and finding your way back
//! to where you left off. The protocol is [`fireside_proto::reads`]; the list of messages that
//! mention you is in `mentions.rs`.
//!
//! - **Counts** are what the server last counted (when this connected, or since) plus what has
//!   arrived after that. Servers from before [`READS_SINCE`] keep none, so there it's only what
//!   arrived, and other devices don't hear what you read here.
//! - **Reading** is having a channel's newest messages in front of you (see
//!   [`State::mark_read`]). A position only moves forward, here as on the server, so an answer
//!   that was overtaken can't bring back what you've read since.
//! - **The line** marks where the unread messages began when you opened the channel, since opening
//!   it is what makes them read. It stays until you open another channel, or dismiss it.
//!
//! Nothing here makes a sound or flashes: what a server says you missed only changes counts.
//! Alerts are for messages as they arrive, from [`ServerMsg::Text`] alone, and are
//! `State::alert`'s business (see [`crate::notify`]). The settings for them leave these counts be.

use std::collections::HashMap;

use fireside_core::Command;
use fireside_proto::{
    Channel, ChannelId, ChannelKind, ChannelRead, ClientMsg, MessageId, READS_SINCE, ServerMsg, VOICE_CHAT_SINCE,
};
use rune::{Tx, WakeKey};

use crate::slow_mode::now_ms;
use crate::state::{Page, Server, State, Status};

/// The timer for what's waiting to be sent.
const WAKE: WakeKey = WakeKey::new(0x7265_6164_7300);
/// While messages keep coming in, the server hears what's been read this often.
const PACE_MS: i64 = 2_000;
/// Messages kept one by one, per channel, before they're only counted.
const MAX_LIVE: usize = 200;

/// One server's unread messages.
#[derive(Default)]
pub struct Reads {
    channels: HashMap<ChannelId, Unread>,
    /// Where the unread messages began in the channel that's open.
    pub line: Option<Line>,
    /// The counts have to be asked for (again).
    refresh: bool,
    /// When the server was last asked or told anything, and when it's next due. Unix
    /// milliseconds.
    sent_at: i64,
    due: Option<i64>,
}

/// Where the unread messages began when you opened a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub channel: ChannelId,
    /// The oldest of them. It may have been deleted since; then it's the next one.
    pub first: MessageId,
    pub count: u32,
    /// The bar that leads there has been used, or closed.
    pub hidden: bool,
}

#[derive(Default)]
struct Unread {
    /// As it was last counted.
    base: ChannelRead,
    /// `base` came from the server over this connection.
    fresh: bool,
    /// Messages by others that arrived since, by id, and whether they mention you.
    live: Vec<(MessageId, bool)>,
    /// How far it's been read on this device, which the server may not know yet.
    marked: MessageId,
    /// How far the server was told, over this connection.
    told: MessageId,
    /// The newest message there was before this connection, and how far the server last said was
    /// read. A server where either is less now went back to a backup, or was set up anew.
    newest: MessageId,
    confirmed: MessageId,
}

impl Unread {
    fn read(&self) -> MessageId {
        self.base.read.max(self.marked)
    }

    /// Whether what the server counted still stands: not once that has been read here.
    fn counted(&self) -> bool {
        self.base.unread > 0 && self.marked < self.base.latest
    }

    fn waiting(&self) -> impl Iterator<Item = &(MessageId, bool)> {
        let read = self.read().max(self.base.latest);
        self.live.iter().filter(move |(id, _)| *id > read)
    }

    fn unread(&self) -> u32 {
        (if self.counted() { self.base.unread } else { 0 }) + self.waiting().count() as u32
    }

    fn mentions(&self) -> u32 {
        let live = self.waiting().filter(|(_, mention)| *mention).count() as u32;
        (if self.counted() { self.base.mentions } else { 0 }) + live
    }

    fn first(&self) -> Option<MessageId> {
        let counted = self.counted().then(|| self.base.first_unread.unwrap_or(0).max(self.read() + 1));
        counted.or_else(|| self.waiting().next().map(|(id, _)| *id))
    }

    /// The newest message known of.
    fn latest(&self) -> MessageId {
        self.live.last().map_or(0, |(id, _)| *id).max(self.base.latest)
    }

    /// Turns everything into a count.
    fn fold(&mut self) {
        self.base = ChannelRead {
            latest: self.latest(),
            read: self.read(),
            first_unread: self.first(),
            unread: self.unread(),
            mentions: self.mentions(),
            ..Default::default()
        };
        self.live.clear();
    }

    /// The server counted again.
    fn counted_again(&mut self, base: ChannelRead) {
        // A position never moves back, so this was overtaken. Over a new connection it may be right:
        // the server may have been set up anew.
        if self.fresh && base.read < self.base.read {
            return;
        }
        if !self.fresh {
            self.fresh = true;
            // What was read just before the connection went may be news to the server. But not if its
            // ids may stand for other messages now: that they went back looks the same as the
            // newest being deleted, and then it's better to show something twice than never.
            if base.latest < self.newest.max(self.marked) || base.read < self.confirmed {
                self.marked = 0;
            }
        }
        self.confirmed = base.read;
        self.live.retain(|(id, _)| *id > base.latest);
        self.base = base;
    }
}

impl Reads {
    pub fn unread(&self, channel: ChannelId) -> u32 {
        self.channels.get(&channel).map_or(0, Unread::unread)
    }

    /// Unread messages in `channel` that mention you.
    pub fn mentions(&self, channel: ChannelId) -> u32 {
        self.channels.get(&channel).map_or(0, Unread::mentions)
    }

    pub fn is_unread(&self, channel: ChannelId) -> bool {
        self.unread(channel) > 0
    }

    pub fn any_unread(&self) -> bool {
        self.channels.values().any(|c| c.unread() > 0)
    }

    /// Unread messages that mention you, in every channel.
    pub fn mention_total(&self) -> u32 {
        self.channels.values().map(Unread::mentions).sum()
    }

    /// Whether `message` is one you haven't read.
    pub fn is_new(&self, channel: ChannelId, message: MessageId) -> bool {
        self.channels.get(&channel).is_some_and(|c| c.unread() > 0 && message > c.read())
    }

    /// The oldest unread message, by id: it may have been deleted since.
    pub fn first_unread(&self, channel: ChannelId) -> Option<MessageId> {
        self.channels.get(&channel).and_then(Unread::first)
    }

    /// Someone else's message arrived.
    pub(crate) fn arrived(&mut self, channel: ChannelId, id: MessageId, mention: bool) {
        let c = self.channels.entry(channel).or_default();
        // Unless the server has counted it already. A count from an earlier connection can't have.
        if (id > c.base.latest || !c.fresh)
            && let Err(at) = c.live.binary_search_by_key(&id, |(id, _)| *id)
        {
            c.live.insert(at, (id, mention));
            if c.live.len() > MAX_LIVE {
                c.fold();
            }
        }
    }

    /// Everything in `channel` up to `message` has been read. True if that's news.
    fn mark(&mut self, channel: ChannelId, message: MessageId) -> bool {
        let c = self.channels.entry(channel).or_default();
        let news = message > c.read();
        c.marked = c.marked.max(message);
        news
    }

    /// What the server said about some channels.
    pub(crate) fn counted(&mut self, reads: &[ChannelRead], channels: &[Channel]) {
        for read in reads.iter().filter(|r| channels.iter().any(|c| c.id == r.channel)) {
            self.channels.entry(read.channel).or_default().counted_again(read.clone());
        }
    }

    pub(crate) fn deleted(&mut self, channel: ChannelId, message: MessageId) {
        let Some(c) = self.channels.get_mut(&channel) else { return };
        let before = c.live.len();
        c.live.retain(|(id, _)| *id != message);
        // Among those the server counted, only it knows what's left.
        self.refresh |= before == c.live.len() && c.counted() && message > c.read() && message <= c.base.latest;
    }

    /// Someone's message was edited, and does or doesn't mention you now.
    pub(crate) fn edited(&mut self, channel: ChannelId, message: MessageId, mention: bool) {
        let Some(c) = self.channels.get_mut(&channel) else { return };
        match c.live.iter_mut().find(|(id, _)| *id == message) {
            Some(live) => live.1 = mention,
            None => self.refresh |= c.counted() && message > c.read() && message <= c.base.latest,
        }
    }

    /// The channels you can see are now these. The others' counts go, and new ones have to be
    /// asked for.
    /// `voice_chats`: whether voice channels have chats there. If not, what was counted in them on
    /// another connection is in a place nobody can open.
    pub(crate) fn set_channels(&mut self, channels: &[Channel], voice_chats: bool) {
        let mut chats = channels.iter().filter(|c| c.kind == ChannelKind::Text || voice_chats);
        self.channels.retain(|id, _| chats.clone().any(|c| c.id == *id));
        self.line.take_if(|l| !chats.clone().any(|c| c.id == l.channel));
        self.refresh |= chats.any(|c| self.channels.get(&c.id).is_none_or(|known| !known.fresh));
    }

    /// What mentions you may have changed.
    pub(crate) fn recount(&mut self) {
        self.refresh = true;
    }

    /// Connected: the counts from before stand until the server sends its own. `voice_chats` as in
    /// [`Self::set_channels`].
    pub(crate) fn connected(&mut self, channels: &[Channel], voice_chats: bool) {
        for c in self.channels.values_mut() {
            c.newest = c.latest();
            c.fold();
            c.fresh = false;
            c.told = 0;
        }
        self.set_channels(channels, voice_chats);
        self.refresh = true;
        self.sent_at = 0;
        self.due = None;
    }

    /// Where the server has to be told more has been read, and up to where.
    fn untold(&self) -> Vec<(ChannelId, MessageId)> {
        let behind = |c: &Unread| c.fresh && c.marked > c.base.read.max(c.told);
        self.channels.iter().filter(|(_, c)| behind(c)).map(|(id, c)| (*id, c.marked)).collect()
    }
}

impl Server {
    /// Whether the server keeps what you've read, for all your devices.
    pub fn keeps_reads(&self) -> bool {
        self.status == Status::Online && self.supports(READS_SINCE)
    }
}

impl State {
    /// Marks the channel on screen read, if it's really in view: up to the newest message that's
    /// loaded, and not while it shows older ones.
    pub(crate) fn mark_read(&mut self) {
        self.read_on_screen(true, true);
    }

    /// A message arrived in the channel in front of you. With `line`, there were unread ones
    /// before it.
    pub(crate) fn read_arrival(&mut self, line: bool) {
        self.read_on_screen(line, false);
    }

    fn read_on_screen(&mut self, line: bool, at_once: bool) {
        if self.page != Page::Server || !self.window_focused || !self.chat_visible() {
            return;
        }
        let Some(index) = self.selected.filter(|i| *i < self.servers.len()) else { return };
        let server = &mut self.servers[index];
        let Some(channel) = server.text_channel else { return };
        // The new ones aren't what's showing.
        if server.detached.contains_key(&channel) {
            return;
        }
        let Some(newest) = server.messages.get(&channel).and_then(|l| l.last()).map(|m| m.id) else { return };
        // The server's count comes first: it says where the unread messages begin.
        if server.keeps_reads() && !server.reads.channels.get(&channel).is_some_and(|c| c.fresh) {
            return;
        }
        if line && let Some(first) = server.reads.first_unread(channel).filter(|f| *f <= newest) {
            let count = server.reads.unread(channel);
            server.reads.line = Some(Line { channel, first, count, hidden: false });
        }
        let mentions = server.ping_total();
        if server.reads.mark(channel, newest) {
            let changed = server.ping_total() != mentions;
            self.sync_reads(index, at_once);
            if changed {
                self.sync_taskbar();
            }
        }
    }

    /// Marks everything in `channel` of the server at `index` read, or in all of its channels:
    /// every message known of by now, wherever you are.
    pub fn mark_all_read(&mut self, index: usize, channel: Option<ChannelId>) {
        let Some(server) = self.servers.get_mut(index) else { return };
        for (id, c) in server.reads.channels.iter_mut().filter(|(id, _)| channel.is_none_or(|only| only == **id)) {
            c.marked = c.marked.max(if c.unread() > 0 { c.latest() } else { 0 });
            server.reads.line.take_if(|l| l.channel == *id);
        }
        self.sync_reads(index, true);
        self.sync_taskbar();
        self.mentions_marked(index);
    }

    /// Sends the server what it has to know and asks what there is to ask: now, or in a moment if
    /// it only just heard from us. `at_once` doesn't wait.
    pub(crate) fn sync_reads(&mut self, index: usize, at_once: bool) {
        let server = &mut self.servers[index];
        if !server.keeps_reads() {
            return;
        }
        let id = server.bookmark.id;
        let reads = &mut server.reads;
        let channels = reads.untold();
        if channels.is_empty() && !reads.refresh {
            reads.due = None;
            return;
        }
        let now = now_ms();
        // `abs`: the clock may have been set back.
        if !at_once && (now - reads.sent_at).abs() < PACE_MS {
            reads.due.get_or_insert(now + PACE_MS);
            return;
        }
        reads.sent_at = now;
        reads.due = None;
        for (channel, message) in &channels {
            if let Some(c) = reads.channels.get_mut(channel) {
                c.told = *message;
            }
        }
        let refresh = std::mem::take(&mut reads.refresh);
        if !channels.is_empty() {
            self.command(Command::Send { server: id, msg: ClientMsg::MarkRead { channels } });
        }
        if refresh {
            self.command(Command::Send { server: id, msg: ClientMsg::FetchReadState });
        }
    }

    /// Tells every server now what's still waiting to be sent: there's no later, as the identity
    /// that read it is about to be switched, or the app to end.
    pub(crate) fn flush_reads(&mut self) {
        for i in 0..self.servers.len() {
            self.sync_reads(i, true);
        }
    }

    /// Sends what has waited long enough, then arms the timer for the rest. Runs from `poll` and
    /// after each core event, like [`Self::reconnect_due`].
    pub fn reads_due(&mut self, tx: &mut Tx) {
        let now = now_ms();
        for i in 0..self.servers.len() {
            if self.servers[i].reads.due.is_some_and(|at| at <= now) {
                self.sync_reads(i, true);
            }
        }
        if let Some(at) = self.servers.iter().filter(|s| s.keeps_reads()).filter_map(|s| s.reads.due).min() {
            tx.wake_at_unix_key(WAKE, at);
        }
    }

    /// Before the server at `index` applies `msg`: what doesn't depend on whether you're looking.
    pub(crate) fn reads_saw(&mut self, index: usize, msg: &ServerMsg) {
        let server = &mut self.servers[index];
        match msg {
            ServerMsg::ReadState(reads) => server.reads.counted(reads, &server.channels),
            ServerMsg::MessageDeleted { channel, message } => server.reads.deleted(*channel, *message),
            ServerMsg::MessageEdited(m) if !server.is_my_uid(&m.author_uid) => {
                let mention = server.mentions_me(m);
                server.reads.edited(m.channel, m.id, mention);
            }
            ServerMsg::ChannelsUpdated(channels) => {
                let voice_chats = server.supports(VOICE_CHAT_SINCE);
                server.reads.set_channels(channels, voice_chats);
            }
            _ => {}
        }
    }

    /// The line in the channel on screen, if there is one.
    pub fn new_line(&self) -> Option<&Line> {
        let server = self.current()?;
        server.reads.line.as_ref().filter(|l| server.text_channel == Some(l.channel))
    }

    /// "Jump to first unread": goes to the line, however far back that is.
    pub fn jump_to_new(&mut self, tx: &mut Tx) {
        let Some((channel, first)) = self.new_line().map(|l| (l.channel, l.first)) else { return };
        self.hide_new_bar();
        self.jump_near(channel, first, tx);
    }

    /// Closes the bar that leads to the line. The line itself stays.
    pub fn hide_new_bar(&mut self) {
        if let Some(line) = self.current_mut().and_then(|s| s.reads.line.as_mut()) {
            line.hidden = true;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use fireside_core::{Event, ServerEvent};
    use fireside_proto::TextMessage;

    use super::*;

    pub(crate) const ME: &str = "ember-uid-0000000000000000000";

    /// Connected to a server that keeps what you've read, with #general (1) open and #screenshots
    /// (2) beside it, both read up to message 100. With what's sent to the server since last asked.
    pub(crate) fn connected() -> (State, impl FnMut() -> Vec<ClientMsg>) {
        let mut s = crate::offline_state();
        crate::members(&mut s);
        s.servers[0].protocol = fireside_proto::PROTOCOL_VERSION;
        s.servers[0].messages.clear();
        s.servers[0].reads = Default::default();
        let (core, mut rx) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        apply(&mut s, ServerMsg::ReadState(vec![read(1, 100, 100, 0, 0), read(2, 100, 100, 0, 0)]));
        apply(&mut s, history(1, 90..=100));
        let mut sent = move || {
            let sent = std::iter::from_fn(|| rx.try_recv().ok()).filter_map(|c| match c {
                Command::Send { msg, .. } => Some(msg),
                _ => None,
            });
            sent.collect::<Vec<_>>()
        };
        sent();
        (s, sent)
    }

    pub(crate) fn apply(s: &mut State, msg: ServerMsg) {
        let server = s.servers[0].bookmark.id;
        s.apply(Event::Server { server, event: ServerEvent::Message(msg) });
    }

    /// You're moved to `channel`'s call, or out of voice.
    pub(crate) fn moved(s: &mut State, channel: Option<ChannelId>) {
        let mut me = s.servers[0].me().expect("you").clone();
        me.voice_channel = channel;
        apply(s, ServerMsg::UserUpdated(me));
    }

    pub(crate) fn without(s: &mut State, channel: ChannelId) {
        let channels = s.servers[0].channels.iter().filter(|c| c.id != channel).cloned().collect();
        apply(s, ServerMsg::ChannelsUpdated(channels));
    }

    pub(crate) fn text(channel: ChannelId, id: MessageId, who: &str) -> TextMessage {
        TextMessage { channel, ..crate::chat_message(id, who, 0, "hi", None) }
    }

    fn history(channel: ChannelId, ids: std::ops::RangeInclusive<MessageId>) -> ServerMsg {
        ServerMsg::History { channel, messages: ids.map(|id| text(channel, id, "Wren")).collect() }
    }

    /// `latest`, `read`, then how many are unread and mention you, the first of them right after.
    pub(crate) fn read(
        channel: ChannelId,
        latest: MessageId,
        read: MessageId,
        unread: u32,
        mentions: u32,
    ) -> ChannelRead {
        ChannelRead { channel, latest, read, first_unread: (unread > 0).then_some(read + 1), unread, mentions }
    }

    fn counts(s: &State, channel: ChannelId) -> (u32, u32) {
        (s.servers[0].reads.unread(channel), s.servers[0].reads.mentions(channel))
    }

    pub(crate) fn marks(sent: Vec<ClientMsg>) -> Vec<(ChannelId, MessageId)> {
        let marks = sent.into_iter().filter_map(|m| match m {
            ClientMsg::MarkRead { channels } => Some(channels),
            _ => None,
        });
        let mut marks: Vec<_> = marks.flatten().collect();
        marks.sort();
        marks
    }

    fn reconnect(s: &mut State) {
        reconnect_on(s, fireside_proto::PROTOCOL_VERSION);
    }

    /// The connection goes, and comes back with the server on protocol `version`.
    pub(crate) fn reconnect_on(s: &mut State, version: u32) {
        let back = signed_in(s, version);
        come_back(s, back);
    }

    /// The event that would connect you to what's there now, on protocol `version`.
    pub(crate) fn signed_in(s: &State, version: u32) -> ServerEvent {
        let sv = &s.servers[0];
        ServerEvent::Connected {
            version,
            session: sv.session.unwrap(),
            info: sv.info.clone().unwrap(),
            roles: sv.roles.clone(),
            channels: sv.channels.clone(),
            users: sv.users.clone(),
            categories: sv.categories.clone(),
        }
    }

    pub(crate) fn come_back(s: &mut State, back: ServerEvent) {
        let id = s.servers[0].bookmark.id;
        s.apply(Event::Server { server: id, event: ServerEvent::Disconnected { reason: "lost".into() } });
        s.apply(Event::Server { server: id, event: back });
    }

    #[test]
    fn what_arrives_adds_to_what_the_server_counted_once() {
        let (mut s, _) = connected();
        apply(&mut s, ServerMsg::Text(text(2, 101, "Wren")));
        let mut ping = text(2, 102, "Wren");
        ping.pings = vec![ME.into()];
        apply(&mut s, ServerMsg::Text(ping.clone()));
        apply(&mut s, ServerMsg::Text(text(2, 103, "ember")));
        assert_eq!(counts(&s, 2), (2, 1), "yours isn't news to you");
        // Counted by the server while they were on their way, before and after.
        apply(&mut s, ServerMsg::ReadState(vec![read(2, 102, 100, 2, 1)]));
        assert_eq!(counts(&s, 2), (2, 1));
        apply(&mut s, ServerMsg::Text(ping));
        assert_eq!(counts(&s, 2), (2, 1));
        apply(&mut s, ServerMsg::Text(text(2, 104, "Wren")));
        assert_eq!(counts(&s, 2), (3, 1));
        assert_eq!(s.servers[0].reads.first_unread(2), Some(101));
        // Read on another device, up to 102.
        apply(&mut s, ServerMsg::ReadState(vec![read(2, 104, 102, 1, 0)]));
        assert_eq!(counts(&s, 2), (1, 0));
        assert_eq!(s.servers[0].ping_total(), 0);
    }

    #[test]
    fn opening_a_channel_reads_whats_loaded_and_keeps_where_it_began() {
        let (mut s, mut sent) = connected();
        apply(&mut s, ServerMsg::ReadState(vec![read(2, 160, 100, 60, 2)]));
        s.select_text_channel(2);
        assert_eq!(counts(&s, 2), (60, 2), "nothing to see yet");
        assert_eq!(marks(sent()), []);
        apply(&mut s, history(2, 111..=160));
        assert_eq!(counts(&s, 2), (0, 0));
        assert_eq!(marks(sent()), [(2, 160)]);
        let line = Line { channel: 2, first: 101, count: 60, hidden: false };
        assert_eq!(s.new_line(), Some(&line));

        // An answer from before that brings nothing back, and more messages don't move the line.
        apply(&mut s, ServerMsg::ReadState(vec![read(2, 160, 100, 60, 2)]));
        apply(&mut s, ServerMsg::Text(text(2, 161, "Wren")));
        assert_eq!(counts(&s, 2), (0, 0));
        assert_eq!(s.new_line(), Some(&line));

        // Further back than what's loaded.
        s.jump_to_new(&mut Tx::default());
        let asked = ClientMsg::FetchHistoryAround { channel: 2, message: 101 };
        assert!(sent().contains(&asked));
        assert!(s.new_line().is_some_and(|l| l.hidden));
        // It has been deleted since: the next one will do.
        let messages = (90..=126).filter(|id| *id != 101).map(|id| text(2, id, "Wren")).collect();
        apply(&mut s, ServerMsg::HistoryAround { channel: 2, message: 101, messages, start: false, end: false });
        assert_eq!(s.replies.flash.as_ref().map(|(k, _)| k.as_str()), Some("msg-102"));
        assert_eq!(s.servers[0].notice, None);

        s.select_text_channel(1);
        assert_eq!(s.new_line(), None);
        s.select_text_channel(2);
        assert_eq!(s.new_line(), None, "all read by now");
    }

    #[test]
    fn only_whats_in_view_is_read() {
        let (mut s, mut sent) = connected();
        s.window_focus(false);
        apply(&mut s, ServerMsg::Text(text(1, 101, "Wren")));
        apply(&mut s, ServerMsg::Text(text(1, 102, "Wren")));
        assert_eq!(counts(&s, 1), (2, 0));
        assert_eq!(marks(sent()), []);
        s.window_focus(true);
        assert_eq!(counts(&s, 1), (0, 0));
        assert_eq!(marks(sent()), [(1, 102)]);
        assert_eq!(s.new_line().map(|l| (l.first, l.count)), Some((101, 2)));
        // Behind the settings it isn't either.
        s.open_user_settings(crate::state::UserTab::Privacy);
        apply(&mut s, ServerMsg::Text(text(1, 103, "Wren")));
        assert_eq!(counts(&s, 1), (1, 0));
        s.close_settings();
        assert_eq!(counts(&s, 1), (0, 0));
    }

    #[test]
    fn messages_in_front_of_you_are_reported_now_and_then() {
        let (mut s, mut sent) = connected();
        for id in 101..=120 {
            apply(&mut s, ServerMsg::Text(text(1, id, "Wren")));
        }
        assert_eq!(counts(&s, 1), (0, 0));
        assert_eq!(s.new_line(), None);
        let first = marks(sent());
        assert!(first.len() <= 1, "{first:?}");
        s.servers[0].reads.due = Some(0);
        s.reads_due(&mut Tx::default());
        assert_eq!(marks(sent()), [(1, 120)]);
        assert_eq!(s.servers[0].reads.due, None);
        // Told already.
        s.mark_read();
        s.window_focus(false);
        assert_eq!(marks(sent()), []);
        // What waits is sent when the window goes to the back: it may be closed next.
        s.window_focus(true);
        apply(&mut s, ServerMsg::Text(text(1, 121, "Wren")));
        s.window_focus(false);
        assert_eq!(marks(sent()), [(1, 121)]);
    }

    #[test]
    fn coming_back_finds_what_was_missed() {
        let (mut s, mut sent) = connected();
        // Read, but the connection is lost before the server hears.
        s.servers[0].reads.sent_at = now_ms();
        apply(&mut s, ServerMsg::Text(text(1, 101, "Wren")));
        apply(&mut s, ServerMsg::Text(text(2, 102, "Wren")));
        assert_eq!(marks(sent()), []);
        reconnect(&mut s);
        let asked = sent();
        let place = |wanted: &ClientMsg| asked.iter().position(|m| m == wanted).expect("asked for");
        assert!(place(&ClientMsg::FetchReadState) < place(&ClientMsg::FetchHistory { channel: 1 }));
        // The messages on screen don't wait for the member list, which can be long.
        assert!(place(&ClientMsg::FetchHistory { channel: 1 }) < place(&ClientMsg::FetchMembers));
        assert_eq!(counts(&s, 2), (1, 0), "as before, until the server says");
        // Until then nobody knows where the unread ones begin.
        apply(&mut s, history(1, 60..=109));
        assert_eq!(marks(sent()), []);

        apply(&mut s, ServerMsg::ReadState(vec![read(1, 109, 100, 9, 1), read(2, 102, 102, 0, 0)]));
        assert_eq!(marks(sent()), [(1, 109)]);
        // 101 was read before.
        assert_eq!(s.new_line().map(|l| l.first), Some(102));
        assert_eq!((counts(&s, 1), counts(&s, 2)), ((0, 0), (0, 0)));

        // Elsewhere, what was read still gets there.
        let (mut s, mut sent) = connected();
        s.servers[0].reads.sent_at = now_ms();
        apply(&mut s, ServerMsg::Text(text(1, 101, "Wren")));
        s.select_text_channel(2);
        sent();
        reconnect(&mut s);
        apply(&mut s, ServerMsg::ReadState(vec![read(1, 105, 100, 5, 0), read(2, 100, 100, 0, 0)]));
        s.servers[0].reads.due = Some(0);
        s.reads_due(&mut Tx::default());
        assert_eq!(marks(sent()), [(1, 101)]);
    }

    #[test]
    fn a_read_position_doesnt_hide_whats_sent_after_ids_start_over() {
        let (mut s, _) = connected();
        reconnect(&mut s);
        s.window_focus(false);
        apply(&mut s, ServerMsg::Text(text(1, 6, "Wren")));
        apply(&mut s, ServerMsg::ReadState(vec![read(1, 5, 5, 0, 0)]));
        assert_eq!(counts(&s, 1), (1, 0));
    }

    #[test]
    fn a_server_restored_from_a_backup_has_the_last_word() {
        // Read up to 100 here and there, and the backup is from before that. Then its history is
        // shorter, as long as before, or longer, with other messages.
        for (latest, unread) in [(90, 10), (100, 20), (130, 50)] {
            let (mut s, mut sent) = connected();
            s.window_focus(false);
            sent();
            reconnect(&mut s);
            apply(&mut s, ServerMsg::ReadState(vec![read(1, latest, 80, unread, 2), read(2, latest, 80, unread, 0)]));
            assert_eq!((counts(&s, 1), counts(&s, 2)), ((unread, 2), (unread, 0)), "newest is {latest}");
            assert_eq!(s.servers[0].reads.first_unread(1), Some(81));
            s.window_focus(true);
            s.window_focus(false);
            assert_eq!(marks(sent()), [], "newest is {latest}");
        }

        // Known here to be there, though never read: gone, so 101 may be another one too.
        let (mut s, mut sent) = connected();
        s.servers[0].reads.sent_at = now_ms();
        apply(&mut s, ServerMsg::Text(text(1, 101, "Wren")));
        s.window_focus(false);
        apply(&mut s, ServerMsg::Text(text(1, 110, "Wren")));
        reconnect(&mut s);
        sent();
        apply(&mut s, ServerMsg::ReadState(vec![read(1, 105, 100, 5, 0)]));
        s.flush_reads();
        assert_eq!((counts(&s, 1), marks(sent())), ((5, 0), Vec::new()));

        // The same if that arrived over a connection too short for the server to say anything.
        let (mut s, mut sent) = connected();
        s.servers[0].reads.sent_at = now_ms();
        apply(&mut s, ServerMsg::Text(text(1, 101, "Wren")));
        assert_eq!(marks(sent()), []);
        s.window_focused = false;
        reconnect(&mut s);
        apply(&mut s, ServerMsg::Text(text(1, 110, "Wren")));
        reconnect(&mut s);
        sent();
        apply(&mut s, ServerMsg::ReadState(vec![read(1, 105, 100, 5, 0)]));
        s.flush_reads();
        assert_eq!((counts(&s, 1), marks(sent())), ((5, 0), Vec::new()));
    }

    #[test]
    fn what_was_deleted_while_away_leaves_the_rest_as_the_server_has_it() {
        // The newest, which was read and reported, or was not.
        for (position, unread) in [(100, 0), (98, 1)] {
            let (mut s, mut sent) = connected();
            s.window_focus(false);
            reconnect(&mut s);
            sent();
            apply(&mut s, ServerMsg::ReadState(vec![read(1, 99, position, unread, 0)]));
            s.flush_reads();
            assert_eq!((counts(&s, 1), marks(sent())), ((unread, 0), Vec::new()));
            apply(&mut s, ServerMsg::Text(text(1, 101, "Wren")));
            assert_eq!(counts(&s, 1), (unread + 1, 0));
        }
    }

    #[test]
    fn whats_read_just_before_a_disconnect_is_reported_after_it() {
        let (mut s, mut sent) = connected();
        s.servers[0].reads.sent_at = now_ms();
        apply(&mut s, ServerMsg::Text(text(1, 101, "Wren")));
        assert_eq!(marks(sent()), []);
        // Not looking any more. The first time it connects is too short for an answer.
        reconnect(&mut s);
        reconnect(&mut s);
        s.window_focused = false;
        sent();
        apply(&mut s, ServerMsg::ReadState(vec![read(1, 103, 100, 3, 0)]));
        s.servers[0].reads.due = Some(0);
        s.reads_due(&mut Tx::default());
        assert_eq!(marks(sent()), [(1, 101)]);
    }

    #[test]
    fn a_position_never_moves_back_while_connected() {
        let (mut s, _) = connected();
        apply(&mut s, ServerMsg::ReadState(vec![read(2, 130, 120, 10, 1)]));
        // Overtaken by that.
        apply(&mut s, ServerMsg::ReadState(vec![read(2, 130, 100, 30, 3)]));
        assert_eq!(counts(&s, 2), (10, 1));
        // The newest was deleted: read past the newest there is.
        apply(&mut s, ServerMsg::ReadState(vec![read(2, 129, 130, 0, 0)]));
        assert_eq!(counts(&s, 2), (0, 0));
        apply(&mut s, ServerMsg::Text(text(2, 131, "Wren")));
        assert_eq!(counts(&s, 2), (1, 0));
        // A server that was set up anew, or went back to a backup, knows best.
        reconnect(&mut s);
        apply(&mut s, ServerMsg::ReadState(vec![read(2, 9, 4, 5, 2)]));
        assert_eq!(counts(&s, 2), (5, 2));
    }

    #[test]
    fn the_taskbar_follows_what_is_read_elsewhere_or_goes_away() {
        use crate::state::BADGE;
        let (mut s, _) = connected();
        let mentioned = |s: &mut State| {
            let ping = TextMessage { pings: vec![ME.into()], ..text(2, 101, "Wren") };
            apply(s, ServerMsg::Text(ping));
            assert_eq!(BADGE.get(), 1);
        };
        mentioned(&mut s);
        apply(&mut s, ServerMsg::ReadState(vec![read(2, 101, 101, 0, 0)]));
        assert_eq!(BADGE.get(), 0, "read on another device");

        let (mut s, _) = connected();
        mentioned(&mut s);
        apply(&mut s, ServerMsg::MessageDeleted { channel: 2, message: 101 });
        assert_eq!(BADGE.get(), 0, "deleted");

        let (mut s, _) = connected();
        mentioned(&mut s);
        let left = s.servers[0].channels.iter().filter(|c| c.id != 2).cloned().collect();
        apply(&mut s, ServerMsg::ChannelsUpdated(left));
        assert_eq!(BADGE.get(), 0, "hidden");
    }

    #[test]
    fn whats_waiting_is_reported_before_the_app_ends() {
        let (mut s, mut sent) = connected();
        s.servers[0].reads.sent_at = now_ms();
        apply(&mut s, ServerMsg::Text(text(1, 101, "Wren")));
        assert_eq!(marks(sent()), []);
        // With the only way to the core, so that it ends once that's gone out.
        assert!(s.last_words().is_some() && s.core.is_none());
        assert_eq!(marks(sent()), [(1, 101)]);
        assert!(s.last_words().is_none());
    }

    #[test]
    fn restoring_counts_isnt_an_alert() {
        let (mut s, _) = connected();
        s.settings.mention_sound = true;
        let (core, mut rx) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        let mut rang = move || std::iter::from_fn(|| rx.try_recv().ok()).any(|c| matches!(c, Command::PlayMentionCue));
        reconnect(&mut s);
        apply(&mut s, ServerMsg::ReadState(vec![read(1, 100, 100, 0, 0), read(2, 150, 100, 50, 7)]));
        assert_eq!(s.servers[0].ping_total(), 7);
        assert!(!rang());
        let mut ping = text(2, 151, "Wren");
        ping.pings = vec![ME.into()];
        apply(&mut s, ServerMsg::Text(ping));
        assert_eq!(s.servers[0].ping_total(), 8);
        assert!(rang());
    }

    #[test]
    fn marking_all_read_covers_whats_known_and_no_more() {
        let (mut s, mut sent) = connected();
        apply(&mut s, ServerMsg::ReadState(vec![read(2, 160, 100, 60, 2)]));
        apply(&mut s, ServerMsg::Text(text(2, 161, "Wren")));
        s.window_focus(false);
        apply(&mut s, ServerMsg::Text(text(1, 162, "Wren")));
        s.mark_all_read(0, None);
        assert_eq!(marks(sent()), [(1, 162), (2, 161)]);
        assert!(!s.servers[0].reads.any_unread());
        // Sent as it was pressed.
        apply(&mut s, ServerMsg::Text(text(2, 163, "Wren")));
        assert_eq!(counts(&s, 2), (1, 0));
        s.mark_all_read(0, Some(1));
        assert_eq!(counts(&s, 2), (1, 0));
        assert_eq!(marks(sent()), []);
        s.mark_all_read(0, Some(2));
        assert_eq!(marks(sent()), [(2, 163)]);
    }

    #[test]
    fn deleted_and_edited_messages_are_counted_again() {
        let (mut s, mut sent) = connected();
        apply(&mut s, ServerMsg::Text(text(2, 101, "Wren")));
        apply(&mut s, ServerMsg::MessageDeleted { channel: 2, message: 101 });
        assert_eq!(counts(&s, 2), (0, 0));
        apply(&mut s, ServerMsg::Text(text(2, 102, "Wren")));
        let mut edited = text(2, 102, "Wren");
        edited.pings = vec![ME.into()];
        apply(&mut s, ServerMsg::MessageEdited(edited));
        assert_eq!(counts(&s, 2), (1, 1));
        assert_eq!(sent(), []);

        // Among those the server counted, only it can say.
        apply(&mut s, ServerMsg::ReadState(vec![read(2, 130, 100, 30, 3)]));
        s.servers[0].reads.sent_at = 0;
        apply(&mut s, ServerMsg::MessageDeleted { channel: 2, message: 90 });
        assert_eq!(sent(), [], "read long ago");
        apply(&mut s, ServerMsg::MessageDeleted { channel: 2, message: 110 });
        assert_eq!(sent(), [ClientMsg::FetchReadState]);
        // A lot of them at once asks once more, in a moment.
        for message in 111..=120 {
            apply(&mut s, ServerMsg::MessageDeleted { channel: 2, message });
        }
        assert_eq!(sent(), []);
        s.servers[0].reads.due = Some(0);
        s.reads_due(&mut Tx::default());
        assert_eq!(sent(), [ClientMsg::FetchReadState]);
    }

    #[test]
    fn channels_that_go_take_their_counts_and_new_ones_are_asked_about() {
        let (mut s, mut sent) = connected();
        apply(&mut s, ServerMsg::ReadState(vec![read(2, 130, 100, 30, 3)]));
        s.select_text_channel(2);
        apply(&mut s, history(2, 100..=130));
        assert!(s.new_line().is_some());
        let all = s.servers[0].channels.clone();
        // Only those the server has told us about.
        apply(&mut s, ServerMsg::ChannelsUpdated(all.iter().filter(|c| c.id == 1).cloned().collect()));
        assert_eq!((counts(&s, 2), s.servers[0].ping_total()), ((0, 0), 0));
        assert_eq!(s.servers[0].reads.line, None);
        // A late answer about it says nothing about a channel we can't see.
        apply(&mut s, ServerMsg::ReadState(vec![read(2, 130, 100, 30, 3)]));
        assert_eq!(counts(&s, 2), (0, 0));
        sent();
        s.servers[0].reads.sent_at = 0;
        apply(&mut s, ServerMsg::ChannelsUpdated(all));
        assert!(sent().contains(&ClientMsg::FetchReadState));

        // Losing or getting a role changes what mentions you.
        s.servers[0].reads.sent_at = 0;
        let mut me = s.servers[0].me().unwrap().clone();
        me.roles.clear();
        apply(&mut s, ServerMsg::UserUpdated(me));
        assert_eq!(sent(), [ClientMsg::FetchReadState]);
    }

    #[test]
    fn older_servers_count_what_arrives_and_arent_asked() {
        let (mut s, mut sent) = connected();
        s.servers[0].protocol = READS_SINCE - 1;
        s.servers[0].reads = Default::default();
        apply(&mut s, ServerMsg::Text(text(2, 101, "Wren")));
        apply(&mut s, ServerMsg::Text(text(2, 102, "Wren")));
        apply(&mut s, ServerMsg::Text(text(1, 103, "Wren")));
        assert_eq!((counts(&s, 1), counts(&s, 2)), ((0, 0), (2, 0)));
        s.select_text_channel(2);
        apply(&mut s, history(2, 60..=102));
        assert_eq!(counts(&s, 2), (0, 0));
        assert_eq!(s.new_line().map(|l| (l.first, l.count)), Some((101, 2)));
        apply(&mut s, ServerMsg::Text(text(1, 104, "Wren")));
        s.mark_all_read(0, None);
        assert!(!s.servers[0].reads.any_unread());
        let sent = sent();
        assert!(sent.iter().all(|m| matches!(m, ClientMsg::FetchHistory { .. })), "{sent:?}");
    }

    #[test]
    fn a_long_absence_from_a_channel_is_only_counted() {
        let mut reads = Reads::default();
        for id in 1..=1_000 {
            reads.arrived(7, id, id % 10 == 0);
        }
        assert_eq!((reads.unread(7), reads.mentions(7), reads.first_unread(7)), (1_000, 100, Some(1)));
        assert!(reads.channels[&7].live.len() <= MAX_LIVE);
        assert!(reads.mark(7, 1_000));
        assert!(!reads.any_unread());
        assert!(!reads.mark(7, 900), "never back");
        reads.arrived(7, 1_001, true);
        assert_eq!((reads.unread(7), reads.mentions(7), reads.first_unread(7)), (1, 1, Some(1_001)));
    }

    #[test]
    fn what_was_read_is_reported_before_the_identity_is_switched() {
        let (mut s, _) = connected();
        // A second server, further back in the list.
        s.servers[1].protocol = fireside_proto::PROTOCOL_VERSION;
        s.servers[1].status = Status::Online;
        s.servers[1].reads = Default::default();
        s.servers[1].reads.channels.insert(5, Unread { fresh: true, marked: 7, ..Default::default() });
        let ids = [s.servers[0].bookmark.id, s.servers[1].bookmark.id];
        // Both only just heard from us, so what's read now waits.
        for server in &mut s.servers {
            server.reads.sent_at = now_ms();
        }
        for id in 101..=103 {
            apply(&mut s, ServerMsg::Text(text(1, id, "Wren")));
        }
        let (core, mut rx) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        s.sync_reads(0, false);
        s.sync_reads(1, false);
        assert!(rx.try_recv().is_err(), "not yet");

        s.switch_identity("someone-else");
        let sent: Vec<Command> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        let mark = |(server, channel, message): (u64, _, _)| {
            let channels = vec![(channel, message)];
            sent.iter().position(|c| {
                matches!(c, Command::Send { server: to, msg: ClientMsg::MarkRead { channels: read } }
                    if *to == server && *read == channels)
            })
        };
        let switch = sent.iter().position(|c| matches!(c, Command::SwitchIdentity { .. })).unwrap();
        for wanted in [(ids[0], 1, 103), (ids[1], 5, 7)] {
            assert!(mark(wanted).is_some_and(|at| at < switch), "{wanted:?}");
        }
        assert_eq!(switch, sent.len() - 1, "nothing after it");

        // Nothing of it is left for the new identity to send.
        s.apply(Event::IdentitySwitched);
        for server in &mut s.servers {
            server.reads.due = Some(0);
        }
        s.reads_due(&mut Tx::default());
        s.flush_reads();
        let rest = std::iter::from_fn(|| rx.try_recv().ok());
        assert_eq!(rest.filter(|c| matches!(c, Command::Send { msg: ClientMsg::MarkRead { .. }, .. })).count(), 0);
    }

    #[test]
    fn another_identity_starts_with_nothing_read() {
        let (mut s, mut sent) = connected();
        apply(&mut s, ServerMsg::Text(text(2, 101, "Wren")));
        s.toggle_mentions();
        let back = signed_in(&s, fireside_proto::PROTOCOL_VERSION);
        s.apply(Event::IdentitySwitched);
        assert!(!s.servers[0].reads.any_unread());
        assert!(s.mentions.open.is_none());
        sent();
        // Looking at the old one's screen isn't reading as the new one.
        s.window_focus(false);
        s.window_focus(true);
        come_back(&mut s, back);
        apply(&mut s, ServerMsg::ReadState(vec![read(1, 101, 5, 90, 0), read(2, 101, 5, 90, 0)]));
        assert_eq!(marks(sent()), []);
        assert_eq!(counts(&s, 1), (90, 0));
    }
}
