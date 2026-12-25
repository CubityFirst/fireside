//! Links to channels in chat (see [`fireside_proto::channel_link`]): the `#` list in the message
//! box, and turning what's in a box into a message and back. A message has a channel's id, and
//! everything here shows the name your channel list has for it now, or the same neutral words for
//! one that's hidden from you as for one that's gone. Drawing is in `ui/channel_links.rs`.
//!
//! Direct messages belong to no server, so there `#name` is only text.

use std::borrow::Cow;
use std::ops::Range;

use fireside_proto::channel_link::{self, SINCE, UNKNOWN};
use fireside_proto::mention::{self, same_name};
use fireside_proto::{Channel, ChannelId};
use rune::{Mark, MarkRange, TextEdit};

use crate::compose;
use crate::state::{Pick, Server, State, Status, Suggestions};

pub mod scenes;
#[cfg(test)]
mod tests;

/// The channels that links in a server's messages can name.
#[derive(Clone, Copy)]
pub struct Links<'a> {
    /// Bookmark id of the server.
    server: u64,
    channels: &'a [Channel],
    /// False on a server from before links, where `#!5` is just what someone typed.
    on: bool,
}

/// The links of the server with bookmark id `server`.
pub fn of(s: &State, server: u64) -> Links<'_> {
    s.servers.iter().find(|x| x.bookmark.id == server).map_or(Links { server, channels: &[], on: false }, Server::links)
}

/// The channel that `link`, as in a [`Run`](crate::ui::markdown::Run), leads to, if it's to one.
pub fn target(link: &str) -> Option<ChannelId> {
    channel_link::token_at("", link).filter(|(len, _)| *len == link.len()).map(|(_, id)| id)
}

impl Server {
    pub fn links(&self) -> Links<'_> {
        Links { server: self.bookmark.id, channels: &self.channels, on: self.supports(SINCE) }
    }
}

impl<'a> Links<'a> {
    pub fn on(self) -> bool {
        self.on
    }

    /// The chips of every channel there is to link to.
    pub fn chips(self) -> impl Iterator<Item = String> + 'a {
        self.channels.iter().map(move |c| self.chip(c.id))
    }

    /// The channel with `id`, if you can see it.
    pub fn channel(self, id: ChannelId) -> Option<&'a Channel> {
        self.channels.iter().find(|c| c.id == id)
    }

    /// What a chip in a text box carries. The server too: a draft may be taken to another one, where
    /// the same id is another channel.
    fn chip(self, id: ChannelId) -> String {
        format!("{}@{}", channel_link::token(id), self.server)
    }

    /// The channel a chip in a text box is for, if it was made on this server.
    fn chip_channel(self, chip: &str) -> Option<ChannelId> {
        let (link, server) = chip.split_once('@')?;
        target(link).filter(|_| server.parse() == Ok(self.server))
    }

    /// How a link to `id` reads where it's text: `#name`, a voice channel's too, as that's how
    /// it's typed.
    pub fn label(self, id: ChannelId) -> String {
        match self.channel(id) {
            _ if !self.on => channel_link::token(id),
            Some(c) => format!("#{}", c.name),
            None => UNKNOWN.to_owned(),
        }
    }

    /// A message's `body` with its links as names, to copy or to show where only text goes.
    pub fn readable(self, body: &str) -> Cow<'_, str> {
        if !self.on || !body.contains("#!") {
            return Cow::Borrowed(body);
        }
        Cow::Owned(channel_link::untag(body, |id| self.label(id), usize::MAX))
    }

    /// A text box with a message's `body` in it, its links as chips.
    pub fn field(self, body: &str) -> TextEdit {
        if !self.on {
            return TextEdit::new(body);
        }
        let (mut text, mut chips, mut from) = (String::with_capacity(body.len()), Vec::new(), 0);
        for (range, id) in channel_link::tokens(body) {
            text.push_str(&body[from..range.start]);
            let start = text.len();
            text.push_str(&self.label(id));
            chips.push(MarkRange::new(start..text.len(), Mark::Pill(self.chip(id))));
            from = range.end;
        }
        text.push_str(&body[from..]);
        let mut field = TextEdit::new(text);
        if !chips.is_empty() {
            field.set_marks(chips);
        }
        field
    }

    /// What's in a text box, with its chips as links. One that can't be a link where it is (in
    /// code, run on into a word, or on another server) is its name.
    pub fn typed(self, field: &TextEdit) -> String {
        let chips: Vec<(Range<usize>, ChannelId)> =
            field.pills().filter_map(|(range, id)| Some((range, self.chip_channel(id)?))).collect();
        if !self.on || chips.is_empty() {
            return field.text.clone();
        }
        let build = |keep: &dyn Fn(usize) -> bool| {
            let (mut out, mut at, mut from) = (String::with_capacity(field.text.len()), Vec::new(), 0);
            for (i, (range, id)) in chips.iter().enumerate() {
                out.push_str(&field.text[from..range.start]);
                let start = out.len();
                if keep(i) {
                    out.push_str(&channel_link::token(*id));
                } else {
                    out.push_str(&field.text[range.clone()]);
                }
                at.push(start..out.len());
                from = range.end;
            }
            out.push_str(&field.text[from..]);
            (out, at)
        };
        let (all, at) = build(&|_| true);
        let links = channel_link::tokens(&all);
        build(&|i| links.iter().any(|(range, _)| *range == at[i])).0
    }

    /// What's in a text box as it's sent: chips and the names of channels you can see as links.
    pub fn message(self, field: &TextEdit) -> String {
        let typed = self.typed(field);
        if !self.on {
            return typed;
        }
        channel_link::tag(&typed, self.channels.iter().map(|c| (c.name.as_str(), c.id)))
    }
}

/// The `#name` or `#!id` being typed at `caret`: the byte where its `#` is and what follows it up to
/// the caret, as [`compose::at_query`] has it for `@`.
fn hash_query(text: &str, caret: usize) -> Option<(usize, &str)> {
    let before = text.get(..caret)?;
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let (at, _) = before[line_start..]
        .rmatch_indices('#')
        .map(|(i, hash)| (line_start + i, hash))
        .find(|(i, _)| channel_link::starts(&before[..*i]))?;
    Some((at, &before[at + 1..]))
}

impl State {
    /// Whether byte `at` of the draft is part of a chip. A name in one isn't being typed, so nothing
    /// completes it.
    pub(crate) fn in_chip(&self, at: usize) -> bool {
        self.draft.pills().any(|(range, _)| range.contains(&at))
    }

    /// The `#` list for the draft: channels you can see, voice ones too, whose name starts with what
    /// follows the `#` before the caret, or whose id does after `#!`. `None` when it shouldn't show.
    pub(crate) fn channel_suggestions(&self) -> Option<Suggestions> {
        let server = self.current().filter(|s| s.status == Status::Online && s.text_channel.is_some())?;
        if !self.draft.focused || self.who_picker().is_some() || !server.links().on {
            return None;
        }
        let (at, query) = hash_query(&self.draft.text, self.draft.focus)?;
        if self.mention_dismissed == Some(at) || self.in_chip(at) {
            return None;
        }
        let id = query.strip_prefix('!').filter(|id| id.chars().all(|c| c.is_ascii_digit()));
        let fits = |c: &Channel| {
            mention::strip_prefix_ignore_case(&c.name, query).is_some()
                || id.is_some_and(|id| c.id.to_string().starts_with(id))
        };
        let sections = server.sections();
        let mut found: Vec<&Channel> = sections.iter().flat_map(|s| &s.channels).copied().filter(|c| fits(c)).collect();
        // The one that's typed in full first, and the rest as the sidebar has them.
        found.sort_by_key(|c| !(same_name(&c.name, query) || id.is_some_and(|id| c.id.to_string() == id)));
        found.truncate(compose::MAX_SUGGESTIONS);
        let items: Vec<Pick> = found.into_iter().map(|c| Pick::Channel { id: c.id, name: c.name.clone() }).collect();
        if items.is_empty() {
            return None;
        }
        let picked = match &self.mention_pick {
            Some((a, q, i)) if *a == at && q == query => (*i).min(items.len() - 1),
            _ => 0,
        };
        Some(Suggestions { at, query: query.to_owned(), items, picked })
    }

    /// Swaps what's typed from `at` to the caret for a link to channel `id`.
    pub(crate) fn insert_channel_link(&mut self, at: usize, id: ChannelId, name: &str) {
        let Some(chip) = self.current().map(|s| s.links().chip(id)) else { return };
        self.draft.replace_with_pill(at..self.draft.focus, chip, &format!("#{name}"));
        self.draft.insert(" ");
    }

    /// A press on a link in a message of `server`: shows the channel, and for a voice channel its
    /// chat. Never joins a call. Offline it does nothing: there'd be no channel list to come back by.
    pub fn open_channel_link(&mut self, server: u64, id: ChannelId) {
        let here = self.current().filter(|s| s.bookmark.id == server && s.status == Status::Online);
        if here.is_some_and(|s| s.channel(id).is_some_and(|c| s.has_chat(c))) {
            self.select_text_channel(id);
        }
    }

    /// The channels of the server at `index` changed: what's been found there, whose excerpts are
    /// made once, names them as they're called now.
    pub(crate) fn relabel_found(&mut self, index: usize) {
        let server = &self.servers[index];
        let (id, links) = (server.bookmark.id, server.links());
        if self.search.open == Some(id)
            && let Some(results) = &mut self.search.results
        {
            results.found.iter_mut().for_each(|f| f.relabel(&results.query, links));
        }
        if self.mentions.open == Some(id) {
            self.mentions.list.iter_mut().flatten().for_each(|f| f.relabel(&Default::default(), links));
        }
    }
}
