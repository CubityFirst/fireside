//! Text chat in voice channels. It's the chat of any other channel, open in
//! [`Server::text_channel`], so replies, search, pins, read positions and the rest come along.
//! What's here is what differs: it can sit beside the call it belongs to, closing it leads back to
//! the text channel from before, and it keeps a draft of its own. Drawing is in
//! `ui/voice_chat.rs`.

use std::collections::HashMap;

use fireside_proto::{Channel, ChannelId, ChannelKind, Permissions, VOICE_CHAT_SINCE};
use rune::TextEdit;

use crate::compose::Target;
use crate::integrations::Held;
use crate::replies::ReplyDraft;
use crate::state::{Server, State, Status};

pub mod scenes;
#[cfg(test)]
mod tests;

/// `#general`, or `Lounge` for a voice channel, where it's clear that it is one.
pub fn name(c: &Channel) -> String {
    match c.kind {
        ChannelKind::Text => format!("#{}", c.name),
        ChannelKind::Voice => c.name.clone(),
    }
}

/// `#general`, or `Lounge (voice)` for a voice channel, among other channels.
pub fn label(c: &Channel) -> String {
    match c.kind {
        ChannelKind::Text => name(c),
        ChannelKind::Voice => format!("{} (voice)", c.name),
    }
}

impl Server {
    /// Whether `channel` has messages: every text channel, and voice channels unless the server is
    /// too old.
    pub fn has_chat(&self, channel: &Channel) -> bool {
        channel.kind == ChannelKind::Text || self.supports(VOICE_CHAT_SINCE)
    }

    /// Whether `channel`, which had a chat, is known to be gone, hidden from you, or without one now
    /// that the server is an older version. While it's not connected, it's only out of reach.
    pub(crate) fn lost_chat(&self, channel: ChannelId) -> bool {
        self.status == Status::Online && self.channel(channel).is_none_or(|c| !self.has_chat(c))
    }

    /// Something typed for a channel that's gone, and wasn't on screen, was cleared. Said after
    /// whatever else there is to say.
    pub(crate) fn say_draft_cleared(&mut self) {
        const CLEARED: &str = "The message you were writing before was cleared: its channel was removed, or you can \
                               no longer see it.";
        self.notice = Some(match self.notice.take() {
            Some(said) if said.contains(CLEARED) => said,
            Some(said) => format!("{said} {CLEARED}"),
            None => CLEARED.into(),
        });
    }

    pub(crate) fn is_voice(&self, channel: ChannelId) -> bool {
        match self.channel(channel) {
            Some(c) => c.kind == ChannelKind::Voice,
            None => self.open_voice == Some(channel),
        }
    }

    /// The text channel to show once a voice channel's chat closes: the one from before, or the
    /// first in the sidebar.
    pub(crate) fn landing_channel(&self) -> Option<ChannelId> {
        let sections = self.sections();
        let mut text = sections.iter().flat_map(|s| s.channels.iter()).filter(|c| c.kind == ChannelKind::Text);
        self.last_text.filter(|id| self.channel(*id).is_some()).or_else(|| text.next().map(|c| c.id))
    }

    /// `channel` is about to be shown: remembers the text channel to come back to, if that's a
    /// voice channel's chat.
    pub(crate) fn leave_for(&mut self, channel: ChannelId) {
        if !self.is_voice(channel) {
            self.last_text = None;
        } else if let Some(open) = self.text_channel.filter(|id| !self.is_voice(*id)) {
            self.last_text = Some(open);
        }
    }

    /// What closing the call view leads to.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn behind_call(&self) -> Option<&Channel> {
        let open = self.text_channel.filter(|id| self.my_voice_channel() != Some(*id));
        self.channel(open.or_else(|| self.landing_channel())?)
    }
}

/// A server (bookmark id) and one of its channels.
type Spot = (u64, ChannelId);

/// Drafts that aren't in the message box. Text channels share one, as they always have; every
/// voice channel's chat has its own, so what's meant for the people in a call doesn't end up in a
/// text channel when its chat closes, and is there when it opens again.
#[derive(Default)]
pub struct Drafts {
    /// The voice channel whose draft is in the message box, or `None` for the text channels'.
    of: Option<Spot>,
    /// Where it would have been sent.
    at: Option<Spot>,
    kept: HashMap<Option<Spot>, Kept>,
}

struct Kept {
    draft: TextEdit,
    pings: Vec<(String, Target)>,
    /// The message it answers. That can be all there is so far.
    reply: Option<ReplyDraft>,
    /// Set if it's a command, which mustn't be posted as a message.
    held: Option<Held>,
    /// Where it would have been sent when it was put away.
    from: Option<Spot>,
}

impl Drafts {
    /// Whether the message box has a voice channel's draft.
    pub(crate) fn in_use(&self) -> bool {
        self.of.is_some()
    }

    /// What the drafts put away answer.
    pub(crate) fn replies(&mut self) -> impl Iterator<Item = &mut Option<ReplyDraft>> {
        self.kept.values_mut().map(|k| &mut k.reply)
    }

    /// Drops the commands among those put away: they'd run as whoever you are next.
    pub(crate) fn forget_commands(&mut self) {
        self.kept.retain(|_, k| k.held.is_none());
    }

    /// The server was removed.
    pub(crate) fn forget(&mut self, server: u64) {
        self.kept.retain(|of, _| of.is_none_or(|(id, _)| id != server));
    }
}

impl State {
    /// Whether the chat of the call on screen is open beside it.
    pub fn call_chat_open(&self) -> bool {
        self.call_visible() && self.current().is_some_and(|s| s.text_channel == s.my_voice_channel())
    }

    /// Opens the call's chat beside it, or closes it. What was typed there stays.
    pub fn toggle_call_chat(&mut self) {
        if self.call_chat_open() {
            return self.close_call_chat();
        }
        if let Some(channel) = self.current().and_then(|s| s.my_voice_channel()) {
            self.select_text_channel(channel);
        }
    }

    pub fn close_call_chat(&mut self) {
        if !self.call_chat_open() {
            return;
        }
        self.close_search();
        self.close_mentions();
        self.close_pins();
        self.stop_editing();
        let Some(server) = self.current_mut() else { return };
        server.text_channel = server.landing_channel();
        server.last_text = None;
        server.reads.line = None;
        self.settle_draft();
        self.request_history();
        self.restore_refused();
    }

    /// Leaves the call view, not the call, for the channel you were in before.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn back_from_call(&mut self) {
        self.close_call_chat();
        self.close_call();
    }

    /// The channel the message box writes to: its server's bookmark id, and the channel.
    pub(crate) fn writing_in(&self) -> Option<Spot> {
        self.current().and_then(|s| Some((s.bookmark.id, s.text_channel?)))
    }

    /// Whether that's `channel` on `server`, and you may write there. While it's not connected,
    /// nobody knows better.
    pub(crate) fn writes_to(&self, server: u64, channel: ChannelId) -> bool {
        let may = |s: &Server| s.status != Status::Online || s.can_in(channel, Permissions::SEND_MESSAGES);
        self.writing_in() == Some((server, channel)) && self.current().is_some_and(may)
    }

    /// Closes what's open over the message box once it writes to another channel, wherever that
    /// change came from, or you may no longer write there: a GIF, a time to send at or an answer to
    /// "who did you mean" was picked for the channel it was opened in.
    fn settle_popups(&mut self, moved: bool) {
        let (gifs, later) = (&self.gifs.picker, &self.schedule.menu);
        let close_gifs = gifs.as_ref().is_some_and(|p| !self.writes_to(p.server, p.channel));
        let close_later = later.as_ref().is_some_and(|m| !self.writes_to(m.server, m.channel));
        let shut = moved || self.writing_in().is_some_and(|(server, channel)| !self.writes_to(server, channel));
        if close_gifs {
            self.forget_gif_picker();
        }
        if close_later {
            self.schedule.menu = None;
        }
        if shut {
            self.who = None;
            // Reacting doesn't take the permission to write.
            self.chat.picker.take_if(|p| moved || p.react.is_none());
        }
    }

    /// Puts the right draft in the message box after the channel it writes to may have changed.
    pub(crate) fn settle_draft(&mut self) {
        let here = self.writing_in();
        let of = here.filter(|(_, channel)| self.current().is_some_and(|s| s.is_voice(*channel)));
        let from = std::mem::replace(&mut self.voice_drafts.at, here);
        self.settle_popups(from.is_some() && from != here);
        if of == self.voice_drafts.of {
            return;
        }
        let focused = self.draft.focused;
        let draft = std::mem::replace(&mut self.draft, TextEdit::new(""));
        let pings = std::mem::take(&mut self.chosen_pings);
        let reply = self.replies.to.take();
        let held = self.integrations.held.take();
        self.mention_pick = None;
        self.mention_dismissed = None;
        self.tab_cycle = None;
        self.who = None;
        let was = std::mem::replace(&mut self.voice_drafts.of, of);
        if !draft.text.is_empty() || reply.is_some() {
            self.voice_drafts.kept.insert(was, Kept { draft, pings, reply, held, from });
        }
        if let Some(kept) = self.voice_drafts.kept.remove(&of) {
            self.draft = kept.draft;
            self.replies.to = kept.reply;
            self.integrations.held = kept.held;
            // Picks name people and roles on the server they were made on.
            let same = of.is_some() || kept.from.map(|(server, _)| server) == here.map(|(server, _)| server);
            self.chosen_pings = if same { kept.pings } else { Vec::new() };
        }
        self.draft.focused = focused;
    }

    /// After the server at `index` connected, or its channels changed: drops what was being written
    /// and answered, out of sight, in channels that are gone. It mustn't go to another one, nor come
    /// back should the channel. True if there was text among it.
    pub(crate) fn forget_lost_drafts(&mut self, index: usize) -> bool {
        let server = &self.servers[index];
        let gone = |(id, channel): Spot| id == server.bookmark.id && server.lost_chat(channel);
        let lost_reply = |r: &mut ReplyDraft| gone((r.server, r.channel));
        self.replies.to.take_if(lost_reply);
        let mut cleared = false;
        self.voice_drafts.kept.retain(|_, k| {
            k.reply.take_if(lost_reply);
            let lost = k.from.is_some_and(gone);
            cleared |= lost && !k.draft.text.trim().is_empty();
            !lost
        });
        cleared
    }

    /// Another identity is in use now: what the one before was writing in voice channels goes,
    /// wherever it waits. The text channels' draft stays in sight as it always has.
    pub(crate) fn reset_voice_drafts(&mut self) {
        self.voice_drafts.kept.retain(|of, _| of.is_none());
        let voice = self.servers.iter().flat_map(|s| {
            let channels = s.channels.iter().filter(|c| c.kind == ChannelKind::Voice);
            channels.map(|c| (s.bookmark.id, c.id))
        });
        let voice: Vec<Spot> = voice.collect();
        self.forget_refused(&voice);
        if self.voice_drafts.in_use() {
            self.draft.clear();
            self.chosen_pings.clear();
            self.replies.to = None;
            self.mention_pick = None;
            self.mention_dismissed = None;
            self.tab_cycle = None;
            self.who = None;
            self.stop_editing();
            self.forget_gif_picker();
            self.schedule.menu = None;
            self.chat.picker = None;
        }
    }
}
