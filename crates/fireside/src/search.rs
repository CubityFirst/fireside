//! Search in the app, and opening a message wherever it is: from a result or a link to it.
//!
//! - **A server's messages** are searched by the server (see [`fireside_proto::search`]), from the
//!   panel the magnifier in the channel header opens.
//! - **Direct messages** are searched right here, in the copy on this device. Servers only ever
//!   carry them encrypted, and neither they nor what you look for in them is sent anywhere.
//! - **Links to messages** (see [`fireside_core::message_link`]) open only on servers you've
//!   already saved.
//!
//! Drawing is in `ui/search.rs`.

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use fireside_core::Command;
use fireside_core::dm::{Conversation, DmMessage, MessageId as DmId};
use fireside_core::message_link::{self, MessageLink};
use fireside_proto::search::{self, SEARCH_SINCE, SearchQuery};
use fireside_proto::{Channel, ChannelId, ClientMsg, MessageId, ServerMsg, TextMessage};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use rune::{PopupItem, PopupMenu, TextEdit, Tx};

use crate::channel_links::Links;
use crate::state::{Page, Server, State, Status};
use crate::voice_chat;

/// The search field in the panel, and the one over the conversation list.
pub const INPUT: &str = "search/input";
pub const DM_INPUT: &str = "dms/search";
/// The channel filter, which its menu hangs from.
pub const CHANNEL_MENU: &str = "search/channel";
/// Most people suggested for the "from" filter.
const MAX_PEOPLE: usize = 5;
/// Most direct messages listed for one search.
pub const MAX_DM_HITS: usize = 100;
/// Characters of a message shown in a result, and how many of them come before the first match.
const EXCERPT: usize = 200;
const EXCERPT_BEFORE: usize = 50;

pub struct SearchUi {
    /// Bookmark id of the server whose panel is open. The rest of the panel is about that server.
    pub open: Option<u64>,
    pub text: TextEdit,
    /// Only this channel.
    pub channel: Option<ChannelId>,
    /// Who it's from as typed, until one of the people suggested is picked.
    pub from: TextEdit,
    /// Only from this person: their UID and what they're called.
    pub author: Option<(String, String)>,
    /// First and last day to look at.
    pub first_day: TextEdit,
    pub last_day: TextEdit,
    /// Why the last search didn't happen.
    pub error: Option<String>,
    pub results: Option<Results>,
    /// The search that's been sent and not answered, and whether it's for more of `results`.
    waiting: Option<Waiting>,
    last_id: u32,

    pub dm_text: TextEdit,
    /// Counts changes to the conversations, so a search of them is done again only when needed.
    dm_revision: u64,
    dm_found: RefCell<Option<(String, u64, Rc<DmHits>)>>,
}

struct Waiting {
    id: u32,
    query: SearchQuery,
    more: bool,
}

pub struct Results {
    /// What they answer.
    pub(crate) query: SearchQuery,
    /// Newest first.
    pub found: Vec<Found>,
    /// Where the next page starts, if there is one.
    pub next: Option<MessageId>,
}

/// A message the server found.
#[derive(Clone)]
pub struct Found {
    pub message: TextMessage,
    pub excerpt: Excerpt,
}

/// The part of a message that shows why it was found, on one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excerpt {
    pub text: String,
    /// Where in `text` the words searched for are.
    pub matches: Vec<Range<usize>>,
}

/// A direct message that was found.
#[derive(Debug, PartialEq, Eq)]
pub struct DmHit {
    /// Whose conversation it's in.
    pub peer: String,
    pub id: DmId,
    pub outgoing: bool,
    pub sent_at: i64,
    pub excerpt: Excerpt,
}

/// Direct messages that match a search.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct DmHits {
    /// Newest first.
    pub hits: Vec<DmHit>,
    /// There were more than [`MAX_DM_HITS`].
    pub more: bool,
}

impl Default for SearchUi {
    fn default() -> Self {
        let empty = || TextEdit::new("");
        Self {
            open: None,
            text: empty(),
            channel: None,
            from: empty(),
            author: None,
            first_day: empty(),
            last_day: empty(),
            error: None,
            results: None,
            waiting: None,
            last_id: 0,
            dm_text: empty(),
            dm_revision: 0,
            dm_found: RefCell::new(None),
        }
    }
}

impl SearchUi {
    /// A search has been sent and its first page isn't here yet.
    pub fn searching(&self) -> bool {
        self.waiting.as_ref().is_some_and(|w| !w.more)
    }

    /// The next page of results has been asked for.
    pub fn loading_more(&self) -> bool {
        self.waiting.as_ref().is_some_and(|w| w.more)
    }

    /// Empties the panel for `server`. A search still on its way is forgotten.
    fn reset(&mut self, server: Option<u64>) {
        let mut fresh = Self { open: server, last_id: self.last_id, ..Self::default() };
        fresh.dm_text = std::mem::replace(&mut self.dm_text, TextEdit::new(""));
        fresh.dm_revision = self.dm_revision;
        *self = fresh;
    }

    /// What's been filled in, as a query, or why it can't be one.
    fn query(&self, today: Date, tz: &TimeZone) -> Result<SearchQuery, String> {
        if self.author.is_none() && !self.from.text.trim().is_empty() {
            return Err("Choose who it's from in the list.".into());
        }
        let day = |edit: &TextEdit| match edit.text.trim() {
            "" => Ok(None),
            text => day(text, today).map(Some).ok_or_else(|| format!("\u{201c}{text}\u{201d} isn't a date.")),
        };
        let start = |day: Date| day.to_zoned(tz.clone()).ok().map(|z| z.timestamp().as_second());
        let query = SearchQuery {
            text: self.text.text.trim().to_owned(),
            channel: self.channel,
            author: self.author.as_ref().map(|(uid, _)| uid.clone()),
            since: day(&self.first_day)?.and_then(start),
            // The last day counts.
            until: day(&self.last_day)?.and_then(|d| d.tomorrow().ok()).and_then(start),
        };
        query.check()?;
        Ok(query)
    }

    /// A conversation changed.
    pub(crate) fn dms_changed(&mut self) {
        self.dm_revision += 1;
    }

    /// Forgets the search of conversations, and what it found.
    pub(crate) fn close_dms(&mut self) {
        self.dm_text.clear();
        self.dm_revision += 1;
        *self.dm_found.get_mut() = None;
    }
}

/// A day as typed: `2026-12-31`, `today` or `yesterday`.
fn day(text: &str, today: Date) -> Option<Date> {
    match text.to_ascii_lowercase().as_str() {
        "today" => Some(today),
        "yesterday" => today.yesterday().ok(),
        // Only a whole date; jiff would also read one with a time after it.
        iso if iso.len() == 10 => iso.parse().ok(),
        _ => None,
    }
}

/// Words as they're compared: in lower case, one space apart.
fn plain(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().map(lower).collect()
}

/// `c` in lower case, always as one character: `İ` is just `i`, and both of the Greek small sigmas
/// are the same.
fn lower(c: char) -> char {
    if c == 'ς' { 'σ' } else { c.to_lowercase().next().unwrap_or(c) }
}

/// The small letters that the server's index (SQLite's `unicode61 remove_diacritics 2`) takes for
/// a plain one.
const ACCENTED: [(char, &str); 25] = [
    ('a', "àáâãäåāăąǎǟǻȁȃȧḁạảấầẩẫậắằẳẵặ"),
    ('b', "ḃḅḇ"),
    ('c', "çćĉċčḉ"),
    ('d', "ďḋḍḏḑḓ"),
    ('e', "èéêëēĕėęěȅȇȩḕḗḙḛḝẹẻẽếềểễệ"),
    ('f', "ḟ"),
    ('g', "ĝğġģǧǵḡ"),
    ('h', "ĥȟḣḥḧḩḫẖ"),
    ('i', "ìíîïĩīĭįǐȉȋḭḯỉị"),
    ('j', "ĵǰ"),
    ('k', "ķǩḱḳḵ"),
    ('l', "ĺļľḷḹḻḽ"),
    ('m', "ḿṁṃ"),
    ('n', "ñńņňǹṅṇṉṋ"),
    ('o', "òóôõöōŏőơǒǫǭȍȏȫȭȯȱṍṏṑṓọỏốồổỗộớờởỡợ"),
    ('p', "ṕṗ"),
    ('r', "ŕŗřȑȓṙṛṝṟ"),
    ('s', "śŝşšșṡṣṥṧṩ"),
    ('t', "ţťțṫṭṯṱẗ"),
    ('u', "ùúûüũūŭůűųưǔǖǘǚǜȕȗṳṵṷṹṻụủứừửữự"),
    ('v', "ṽṿ"),
    ('w', "ŵẁẃẅẇẉẘ"),
    ('x', "ẋẍ"),
    ('y', "ýÿŷȳẏẙỳỵỷỹ"),
    ('z', "źżžẑẓẕ"),
];

/// A small letter without its accent. `None` for an accent that's a character of its own.
fn without_accent(c: char) -> Option<char> {
    match c {
        '\u{300}'..='\u{36F}' => None,
        _ if c.is_ascii() => Some(c),
        _ => Some(ACCENTED.iter().find(|(_, accented)| accented.contains(c)).map_or(c, |(plain, _)| *plain)),
    }
}

/// Cuts `text` down to the part around the first of the `wanted` words, and finds them in it.
/// With `words`, only at the start of a word and whatever the accents, as the server's index does
/// (and a single letter only by itself).
fn excerpt(text: &str, wanted: &[String], words: bool) -> Excerpt {
    let text: Vec<char> = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().collect();
    let compared = |c: char| if words { without_accent(lower(c)) } else { Some(lower(c)) };
    // What's compared, and where in `text` each character of it is.
    let (lower, places): (Vec<char>, Vec<usize>) =
        text.iter().enumerate().filter_map(|(i, c)| Some((compared(*c)?, i))).unzip();
    let wanted: Vec<Vec<char>> = wanted.iter().map(|w| w.chars().filter_map(compared).collect()).collect();
    let part_of_word = |i: usize| lower.get(i).is_some_and(|c| c.is_alphanumeric());
    let mut found: Vec<Range<usize>> = Vec::new();
    let mut i = 0;
    while i < lower.len() {
        let here = wanted
            .iter()
            .filter(|w| !w.is_empty() && lower[i..].starts_with(w))
            .filter(|w| !words || ((i == 0 || !part_of_word(i - 1)) && (w.len() > 1 || !part_of_word(i + 1))))
            .map(|w| w.len())
            .max();
        match here {
            Some(len) => {
                // With the accents that follow its last letter.
                found.push(places[i]..places.get(i + len).copied().unwrap_or(text.len()));
                i += len;
            }
            None => i += 1,
        }
    }
    let first = found.first().map_or(0, |r| r.start);
    let mut from = 0;
    if text.len() > EXCERPT && first > EXCERPT_BEFORE {
        // From the start of a word, if there's one before the match.
        from = first - EXCERPT_BEFORE;
        from = (from..first).find(|&i| text[i - 1] == ' ').unwrap_or(from);
    }
    let to = text.len().min(from + EXCERPT);
    let mut out = Excerpt { text: String::new(), matches: Vec::new() };
    if from > 0 {
        out.text.push('\u{2026}');
    }
    let mut start = 0;
    for (i, c) in text.iter().enumerate().take(to).skip(from) {
        if found.iter().any(|r| r.start == i) {
            start = out.text.len();
        }
        out.text.push(*c);
        if found.iter().any(|r| r.end == i + 1 && r.start >= from) {
            out.matches.push(start..out.text.len());
        }
    }
    if to < text.len() {
        out.text.push('\u{2026}');
    }
    out
}

impl Found {
    pub fn new(message: TextMessage, query: &SearchQuery, links: Links) -> Self {
        let mut found = Self { message, excerpt: Excerpt { text: String::new(), matches: Vec::new() } };
        found.relabel(query, links);
        found
    }

    /// Makes the excerpt again, with the names channels have now.
    pub fn relabel(&mut self, query: &SearchQuery, links: Links) {
        let wanted: Vec<String> = search::terms(&query.text).iter().map(|t| plain(&t.text)).collect();
        self.excerpt = excerpt(&crate::ui::markdown::plain(&self.message.body, links), &wanted, true);
    }
}

/// Looks through every conversation for messages with all the words in `text` (in any part of a
/// word) and its `"quoted phrases"`, newest first.
fn search_dms<'a>(conversations: impl Iterator<Item = &'a Conversation>, text: &str) -> DmHits {
    let mut wanted: Vec<String> = search::terms(text).iter().map(|t| plain(&t.text)).collect();
    if wanted.is_empty() {
        // No index to look in here, so an emoji is as good as a word.
        wanted.extend(Some(plain(text)).filter(|t| !t.is_empty()));
    }
    if wanted.is_empty() {
        return DmHits::default();
    }
    let mut found: Vec<(i64, usize, &str, &DmMessage)> = Vec::new();
    for c in conversations {
        for (i, m) in c.messages.iter().enumerate() {
            let body = plain(&m.body);
            if wanted.iter().all(|w| body.contains(w)) {
                found.push((m.sent_at, i, &c.contact.uid, m));
            }
        }
    }
    found.sort_by_key(|&(sent_at, i, uid, _)| std::cmp::Reverse((sent_at, i, uid)));
    let more = found.len() > MAX_DM_HITS;
    let hit = |(sent_at, _, uid, m): (i64, usize, &str, &DmMessage)| DmHit {
        peer: uid.to_owned(),
        id: m.id,
        outgoing: m.outgoing,
        sent_at,
        excerpt: excerpt(&m.body, &wanted, false),
    };
    DmHits { hits: found.into_iter().take(MAX_DM_HITS).map(hit).collect(), more }
}

impl Server {
    /// Whether this server can be searched, so the header shows the magnifier.
    pub fn can_search(&self) -> bool {
        self.status == Status::Online && self.supports(SEARCH_SINCE)
    }

    /// What someone is called here: now if they're known, or `fallback`.
    pub fn name_of(&self, uid: &str, fallback: &str) -> String {
        let member = || self.members.iter().flatten().find(|m| m.uid == uid).map(|m| &m.nickname);
        self.user_by_uid(uid).map(|u| &u.nickname).or_else(member).map_or_else(|| fallback.to_owned(), Clone::clone)
    }

    /// People whose name has `typed` in it, online or not, as (UID, name): names that start with
    /// it first.
    fn people_named(&self, typed: &str) -> Vec<(String, String)> {
        let typed = typed.trim().trim_start_matches('@').to_lowercase();
        if typed.is_empty() {
            return Vec::new();
        }
        let online = self.people().into_iter().map(|u| (&u.uid, &u.nickname));
        let shown = self.online_uids();
        let offline =
            self.members.iter().flatten().filter(|m| !shown.contains(m.uid.as_str())).map(|m| (&m.uid, &m.nickname));
        let mut found: Vec<(bool, String, &String, &String)> = online
            .chain(offline)
            .map(|(uid, name)| (name.to_lowercase(), uid, name))
            .filter(|(lower, ..)| lower.contains(&typed))
            .map(|(lower, uid, name)| (!lower.starts_with(&typed), lower, uid, name))
            .collect();
        found.sort();
        found.into_iter().take(MAX_PEOPLE).map(|(.., uid, name)| (uid.clone(), name.clone())).collect()
    }
}

impl State {
    // -----------------------------------------------------------------------------------------
    // Searching a server

    /// Whether the panel shows: it's open for the server in front of you.
    pub fn search_open(&self) -> bool {
        self.current().is_some_and(|s| self.search.open == Some(s.bookmark.id) && s.can_search())
    }

    /// The magnifier in the channel header.
    pub fn toggle_search(&mut self, tx: &mut Tx) {
        if self.search_open() { self.close_search() } else { self.open_search(tx) }
    }

    fn open_search(&mut self, tx: &mut Tx) {
        let Some(server) = self.current().filter(|s| s.can_search()) else { return };
        let id = server.bookmark.id;
        if self.search.open != Some(id) {
            self.search.reset(Some(id));
        }
        self.close_mentions();
        self.close_pins();
        tx.focus_when_shown(INPUT, false);
    }

    pub fn close_search(&mut self) {
        self.search.reset(None);
    }

    /// Ctrl+F (Cmd+F): search what's on screen. False if there's nothing to search there.
    pub fn find_key(&mut self, tx: &mut Tx) -> bool {
        match self.page {
            Page::Server
                if self.current().is_some_and(Server::can_search)
                    && (!self.call_visible() || self.call_chat_open()) =>
            {
                self.open_search(tx);
                true
            }
            Page::Dms => {
                tx.focus(DM_INPUT, false);
                true
            }
            _ => false,
        }
    }

    /// Enter in the search field. A link to a message pasted there opens it.
    pub fn submit_search(&mut self, tx: &mut Tx) {
        let text = self.search.text.text.clone();
        if self.open_message_link(&text, tx) {
            self.search.text.clear();
        } else {
            self.run_search();
        }
    }

    /// Searches for what's filled in.
    pub fn run_search(&mut self) {
        if !self.search_open() {
            return;
        }
        let now = crate::schedule::now();
        match self.search.query(now.date(), now.time_zone()) {
            Ok(query) => {
                self.search.results = None;
                self.send_search(query, None);
            }
            Err(why) => {
                self.search.waiting = None;
                self.search.error = Some(why);
            }
        }
    }

    /// A filter changed: search again, unless nothing has been searched for yet.
    fn refine_search(&mut self) {
        let ui = &self.search;
        if ui.results.is_some() || ui.waiting.is_some() || ui.error.is_some() || !ui.text.text.trim().is_empty() {
            self.run_search();
        }
    }

    /// "Show more" under the results.
    pub fn search_more(&mut self) {
        let Some(results) = self.search.results.as_ref().filter(|_| self.search.waiting.is_none()) else { return };
        let Some(next) = results.next else { return };
        self.send_search(results.query.clone(), Some(next));
    }

    fn send_search(&mut self, query: SearchQuery, before: Option<MessageId>) {
        let Some(server) = self.search.open else { return };
        let ui = &mut self.search;
        ui.last_id = ui.last_id.wrapping_add(1);
        ui.error = None;
        ui.waiting = Some(Waiting { id: ui.last_id, query: query.clone(), more: before.is_some() });
        let msg = ClientMsg::SearchMessages { id: ui.last_id, query, before };
        self.command(Command::Send { server, msg });
    }

    /// The channel filter's menu: every channel you can see that has a chat.
    pub fn search_channel_menu(&mut self, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let mut channels: Vec<_> = server.channels.iter().filter(|c| server.has_chat(c)).collect();
        channels.sort_by_key(|c| (c.name.to_lowercase(), c.id));
        let picked = self.search.channel;
        let mut menu =
            PopupMenu::new().item(PopupItem::new("any", "Every channel").checked(picked.is_none())).separator();
        for c in channels {
            menu = menu.item(PopupItem::new(c.id.to_string(), voice_chat::label(c)).checked(picked == Some(c.id)));
        }
        tx.popup_menu(menu, CHANNEL_MENU.to_owned(), |s: &mut State, pick, _| {
            let Some(pick) = pick else { return };
            s.search.channel = pick.parse().ok();
            s.refine_search();
        });
    }

    /// Who the "from" filter could mean by what's typed in it.
    pub fn search_people(&self) -> Vec<(String, String)> {
        if self.search.author.is_some() {
            return Vec::new();
        }
        self.current().map(|s| s.people_named(&self.search.from.text)).unwrap_or_default()
    }

    /// Picks someone for the "from" filter, or anyone (`None`).
    pub fn set_search_author(&mut self, author: Option<(String, String)>) {
        self.search.author = author;
        self.search.from.clear();
        self.refine_search();
    }

    /// Enter in the "from" field: the first person suggested.
    pub fn submit_search_author(&mut self) {
        match self.search_people().into_iter().next() {
            Some(person) => self.set_search_author(Some(person)),
            None => self.run_search(),
        }
    }

    /// Before the server at `index` applies `msg`: answers to a search, and changes to what it
    /// found.
    pub(crate) fn search_saw(&mut self, index: usize, msg: &ServerMsg) {
        let server = &self.servers[index];
        if self.search.open != Some(server.bookmark.id) {
            return;
        }
        let ui = &mut self.search;
        match msg {
            ServerMsg::SearchResults { id, messages, next } => {
                let Some(waiting) = ui.waiting.take_if(|w| w.id == *id) else { return };
                // Only from channels we can see, as anywhere else.
                let page = messages.iter().filter(|m| server.channel(m.channel).is_some()).cloned();
                let query = waiting.query;
                match ui.results.as_mut().filter(|_| waiting.more) {
                    Some(results) => {
                        // Pages run on downwards; anything else isn't the page that was asked for.
                        let last = results.found.last().map_or(MessageId::MAX, |f| f.message.id);
                        results
                            .found
                            .extend(page.filter(|m| m.id < last).map(|m| Found::new(m, &query, server.links())));
                        results.next = *next;
                    }
                    None => {
                        let found = page.map(|m| Found::new(m, &query, server.links())).collect();
                        ui.results = Some(Results { query, found, next: *next });
                    }
                }
            }
            ServerMsg::SearchFailed { id, reason } => {
                if ui.waiting.take_if(|w| w.id == *id).is_some() {
                    ui.error = Some(reason.clone());
                }
            }
            ServerMsg::MessageDeleted { message, .. } => {
                if let Some(results) = &mut ui.results {
                    results.found.retain(|f| f.message.id != *message);
                }
            }
            ServerMsg::MessageEdited(edited) => {
                if let Some(Results { query, found, .. }) = &mut ui.results
                    && let Some(f) = found.iter_mut().find(|f| f.message.id == edited.id)
                {
                    *f = Found::new(edited.clone(), query, server.links());
                }
            }
            ServerMsg::ChannelsUpdated(channels) => {
                let id = server.bookmark.id;
                self.search_channels(id, channels);
            }
            _ => {}
        }
    }

    /// The channels you can see on `server` are now these: nothing stays of the others.
    pub(crate) fn search_channels(&mut self, server: u64, channels: &[Channel]) {
        let ui = &mut self.search;
        if ui.open != Some(server) {
            return;
        }
        let gone = |id: ChannelId| !channels.iter().any(|c| c.id == id);
        if let Some(results) = &mut ui.results {
            results.found.retain(|f| !gone(f.message.channel));
        }
        if ui.channel.is_some_and(gone) {
            ui.channel = None;
            // They were for that channel only.
            ui.results = None;
            ui.waiting = None;
        }
    }

    /// A server (re)connected or went away. What was found may have changed meanwhile, and an
    /// answer still on its way won't come.
    pub(crate) fn search_reset(&mut self, server: u64) {
        if self.search.open == Some(server) {
            self.search.results = None;
            self.search.waiting = None;
            self.search.error = None;
        }
    }

    // -----------------------------------------------------------------------------------------
    // Opening a message

    /// Shows a message in its channel on the server at `index`, highlighted.
    pub fn open_message(&mut self, index: usize, channel: ChannelId, message: MessageId, tx: &mut Tx) {
        let Some(server) = self.servers.get(index) else { return };
        let there = server.channel(channel).is_some_and(|c| server.has_chat(c));
        if self.selected != Some(index) || self.page != Page::Server {
            self.select(index);
        }
        if !there {
            // The same whether it's gone or hidden: the server doesn't say which.
            self.servers[index].notice = Some("That message is in a channel you can't see, or that's gone.".into());
            return;
        }
        if self.servers[index].text_channel != Some(channel) || self.call_visible() {
            self.select_text_channel(channel);
        }
        self.jump_to(channel, message, tx);
    }

    /// The link to a message on the current server, to share.
    pub fn message_link(&self, channel: ChannelId, message: MessageId) -> Option<String> {
        let b = &self.current()?.bookmark;
        MessageLink { address: b.address.clone(), fingerprint: b.fingerprint.clone(), channel, message }.to_url()
    }

    /// The saved server a link is for.
    fn link_server(&self, link: &MessageLink) -> message_link::Server {
        link.find(self.servers.iter().map(|s| (s.bookmark.address.as_str(), s.bookmark.fingerprint.as_deref())))
    }

    /// Where `text` leads if it's a link to a message: which of the saved servers, or why it can't
    /// be opened.
    pub fn follow_link(&self, text: &str) -> Option<Result<(usize, MessageLink), String>> {
        let link = message_link::parse(text)?;
        Some(Err(match self.link_server(&link) {
            message_link::Server::Known(index) if self.servers[index].status == Status::Online => {
                return Some(Ok((index, link)));
            }
            message_link::Server::Known(index) => {
                let name = &self.servers[index].bookmark.name;
                format!("That message is on {name}, which you're not connected to right now.")
            }
            message_link::Server::Unknown => format!(
                "That message is on a server you haven't joined ({}). To see it, ask for an invite and join first.",
                link.address
            ),
            message_link::Server::Different => format!(
                "That link doesn't match the server you've saved at {}, so it wasn't opened. The server may have been \
                 replaced, or the link may be made up.",
                link.address
            ),
        }))
    }

    /// Opens a link to a message, if `text` is one (false if it isn't). Only on a server that's
    /// already saved and connected: a link never adds, joins or connects to one.
    pub fn open_message_link(&mut self, text: &str, tx: &mut Tx) -> bool {
        match self.follow_link(text) {
            None => return false,
            Some(Ok((index, link))) => {
                self.error = None;
                self.open_message(index, link.channel, link.message, tx);
            }
            Some(Err(why)) => self.error = Some(why),
        }
        true
    }

    /// What a link to a message reads as on `here` (a server's bookmark id, if it's shown on one),
    /// or `None` if `url` isn't one. Channel and server names are what this device knows them by.
    pub fn message_link_label(&self, url: &str, here: Option<u64>) -> Option<String> {
        let link = message_link::parse(url)?;
        let message_link::Server::Known(index) = self.link_server(&link) else {
            return Some(format!("message on {}", link.address));
        };
        let server = &self.servers[index];
        let channel = server.channel(link.channel).map(voice_chat::label);
        let server = (here != Some(server.bookmark.id)).then(|| server.bookmark.name.clone());
        let place: Vec<String> = server.into_iter().chain(channel).collect();
        Some(if place.is_empty() { "message".into() } else { format!("{} \u{203a} message", place.join(" ")) })
    }

    // -----------------------------------------------------------------------------------------
    // Searching direct messages

    /// Direct messages that match what's typed over the conversation list, or `None` with nothing
    /// typed. Looked for on this device only.
    pub fn dm_hits(&self) -> Option<Rc<DmHits>> {
        let text = self.search.dm_text.text.trim();
        if text.is_empty() {
            return None;
        }
        let mut found = self.search.dm_found.borrow_mut();
        if let Some((of, revision, hits)) = &*found
            && of == text
            && *revision == self.search.dm_revision
        {
            return Some(hits.clone());
        }
        let hits = Rc::new(search_dms(self.dms.conversations.values(), text));
        *found = Some((text.to_owned(), self.search.dm_revision, hits.clone()));
        Some(hits)
    }

    /// Opens a direct message that was found. The list of them stays, to look at the next.
    pub fn open_dm_hit(&mut self, peer: &str, message: DmId, tx: &mut Tx) {
        self.select_dm(peer);
        self.dm_jump_to(message, tx);
    }

    pub fn close_dm_search(&mut self) {
        self.search.close_dms();
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::{CoreHandle, Event, ServerEvent};
    use rune::{Env, Key, KeyEvent, Mods, Runtime};

    use super::*;

    type Sent = Box<dyn FnMut() -> Vec<Command>>;

    /// A scene in a headless window, and what it sends.
    fn window(scene: fn(&mut State)) -> (Runtime<State>, Sent) {
        let mut s = crate::offline_state();
        scene(&mut s);
        for server in &mut s.servers {
            server.protocol = fireside_proto::PROTOCOL_VERSION;
        }
        let (core, mut rx) = CoreHandle::detached();
        s.core = Some(core);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let sent = Box::new(move || std::iter::from_fn(|| rx.try_recv().ok()).collect());
        (rt, sent)
    }

    fn click(rt: &mut Runtime<State>, key: &str) {
        rt.click(key);
        rt.frame(0.0);
    }

    fn write(rt: &mut Runtime<State>, field: &str, text: &str) {
        click(rt, field);
        for c in text.chars() {
            rt.key(KeyEvent { key: Key::Text(c.to_string()), mods: Mods::default() });
        }
        rt.frame(0.0);
    }

    fn press(rt: &mut Runtime<State>, key: Key) {
        rt.key(KeyEvent { key, mods: Mods::default() });
        rt.frame(0.0);
    }

    fn searches(sent: &mut Sent) -> Vec<(u32, SearchQuery, Option<MessageId>)> {
        sent()
            .into_iter()
            .filter_map(|c| match c {
                Command::Send { server: 1, msg: ClientMsg::SearchMessages { id, query, before } } => {
                    Some((id, query, before))
                }
                _ => None,
            })
            .collect()
    }

    fn message(id: MessageId, channel: ChannelId, body: &str) -> TextMessage {
        TextMessage { channel, ..crate::chat_message(id, "Juniper", 1_766_000_000 + id, body, None) }
    }

    fn arrive(rt: &mut Runtime<State>, msg: ServerMsg) {
        rt.update(|s, tx| {
            s.apply(Event::Server { server: 1, event: ServerEvent::Message(msg) });
            s.reveal_pending(tx);
        });
        rt.frame(0.0);
    }

    fn found(s: &State) -> Vec<MessageId> {
        s.search.results.iter().flat_map(|r| &r.found).map(|f| f.message.id).collect()
    }

    #[test]
    fn typing_and_enter_searches_and_a_result_jumps() {
        let (mut rt, mut sent) = window(crate::members);
        click(&mut rt, "chat/search");
        assert!(rt.find("search").is_some());
        write(&mut rt, INPUT, "raid");
        press(&mut rt, Key::Enter);
        let query = SearchQuery { text: "raid".into(), ..Default::default() };
        assert_eq!(searches(&mut sent), [(1, query.clone(), None)]);
        assert!(rt.find("search/searching").is_some());

        // A channel we can't see never shows, whatever the server sends.
        let messages = vec![message(-3, 1, "raid at nine"), message(-4, 9999, "raid"), message(-7, 1, "the raid")];
        arrive(&mut rt, ServerMsg::SearchResults { id: 1, messages, next: Some(-7) });
        assert_eq!(found(&rt.state), [-3, -7]);

        click(&mut rt, "search/more");
        assert_eq!(searches(&mut sent), [(2, query, Some(-7))]);
        let messages = vec![message(-7, 1, "the raid"), message(-9, 1, "raid?")];
        arrive(&mut rt, ServerMsg::SearchResults { id: 2, messages, next: None });
        assert_eq!(found(&rt.state), [-3, -7, -9], "added on, once each");
        assert!(rt.find("search/more").is_none());

        click(&mut rt, "search/result--9");
        let jump = ClientMsg::FetchHistoryAround { channel: 1, message: -9 };
        assert!(sent().iter().any(|c| matches!(c, Command::Send { server: 1, msg } if *msg == jump)));
        let page = vec![message(-10, 1, "a"), message(-9, 1, "raid?"), message(-8, 1, "b")];
        arrive(&mut rt, ServerMsg::HistoryAround { channel: 1, message: -9, messages: page, start: false, end: false });
        assert!(rt.find("msg--9").is_some());
        assert!(rt.find("search").is_some(), "the results stay, to look at the next");
        click(&mut rt, "chat/latest");
        assert!(sent().iter().any(|c| matches!(c, Command::Send { msg: ClientMsg::FetchHistory { channel: 1 }, .. })));

        press(&mut rt, Key::Escape);
        assert!(rt.find("search").is_none());
    }

    #[test]
    fn filters_go_with_the_search() {
        let (mut rt, mut sent) = window(crate::members);
        click(&mut rt, "chat/search");
        write(&mut rt, "search/from", "juni");
        press(&mut rt, Key::Enter);
        let uid = "Juniper-uid-0000000000000000000";
        assert_eq!(rt.state.search.author.as_ref().map(|(uid, _)| uid.as_str()), Some(uid));
        assert_eq!(searches(&mut sent), [], "picking someone first doesn't search yet");
        click(&mut rt, CHANNEL_MENU);
        let menu = rt.popup_menu().expect("a menu opens");
        assert!(menu.find("any").is_some() && menu.find("1").is_some());
        rt.resolve_popup(Some("1")).unwrap();
        write(&mut rt, "search/first-day", "2026-03-01");
        write(&mut rt, "search/last-day", "2026-03-02");
        press(&mut rt, Key::Enter);
        let asked = searches(&mut sent);
        let [(_, query, None)] = asked.as_slice() else { panic!("{asked:?}") };
        assert_eq!((query.channel, query.author.as_deref()), (Some(1), Some(uid)));
        let day = |s: &str| s.parse::<Date>().unwrap().to_zoned(TimeZone::system()).unwrap().timestamp().as_second();
        assert_eq!((query.since, query.until), (Some(day("2026-03-01")), Some(day("2026-03-03"))), "both days count");

        write(&mut rt, "search/last-day", "x");
        press(&mut rt, Key::Enter);
        assert_eq!(searches(&mut sent), [], "not with a date that isn't one");
        assert!(rt.find("search/error").is_some());
    }

    #[test]
    fn days() {
        let today = "2026-03-01".parse().unwrap();
        for (text, want) in [
            ("2026-12-31", Some("2026-12-31")),
            ("today", Some("2026-03-01")),
            ("Yesterday", Some("2026-02-28")),
            ("2026-02-30", None),
            ("1/2/2026", None),
            ("2026-1-2", None),
            ("2026-12-31T10:00", None),
        ] {
            assert_eq!(day(text, today), want.map(|w| w.parse().unwrap()), "{text}");
        }
    }

    #[test]
    fn stale_answers_and_changes_to_whats_found() {
        let (mut rt, mut sent) = window(crate::members);
        click(&mut rt, "chat/search");
        rt.state.search.text = TextEdit::new("raid");
        rt.state.run_search();
        rt.state.search.text = TextEdit::new("raids");
        rt.state.run_search();
        assert_eq!(searches(&mut sent).len(), 2);
        arrive(&mut rt, ServerMsg::SearchResults { id: 1, messages: vec![message(-1, 1, "raid")], next: None });
        assert!(rt.state.search.results.is_none(), "that was the search before");
        let messages = vec![message(-2, 1, "raids"), message(-3, 1, "raids"), message(-4, 2, "raids")];
        arrive(&mut rt, ServerMsg::SearchResults { id: 2, messages, next: None });

        arrive(&mut rt, ServerMsg::MessageDeleted { channel: 1, message: -2 });
        arrive(&mut rt, ServerMsg::MessageEdited(message(-3, 1, "no raids today")));
        let f = &rt.state.search.results.as_ref().unwrap().found[0];
        assert_eq!((f.message.id, f.excerpt.text.as_str()), (-3, "no raids today"));
        // Channel 2 is hidden from us: so is what was found in it.
        let left = rt.state.servers[0].channels.iter().filter(|c| c.id != 2).cloned().collect();
        arrive(&mut rt, ServerMsg::ChannelsUpdated(left));
        assert_eq!(found(&rt.state), [-3]);

        rt.state.run_search();
        arrive(&mut rt, ServerMsg::SearchFailed { id: 3, reason: "Try again.".into() });
        assert_eq!(rt.state.search.error.as_deref(), Some("Try again."));
        assert!(!rt.state.search.searching());
    }

    /// Connecting again, with or without the channel the search was narrowed to.
    #[test]
    fn the_channel_filter_goes_with_its_channel_on_reconnecting() {
        for (still_there, want) in [(true, Some(2)), (false, None)] {
            let (mut rt, mut sent) = window(crate::members);
            click(&mut rt, "chat/search");
            rt.state.search.channel = Some(2);
            rt.state.search.text = TextEdit::new("raid");
            let s = &rt.state.servers[0];
            let connected = ServerEvent::Connected {
                version: fireside_proto::PROTOCOL_VERSION,
                session: s.session.unwrap(),
                info: s.info.clone().unwrap(),
                roles: s.roles.clone(),
                channels: s.channels.iter().filter(|c| still_there || c.id != 2).cloned().collect(),
                users: s.users.clone(),
                categories: s.categories.clone(),
            };
            rt.state.apply(Event::Server { server: 1, event: connected });
            assert_eq!(rt.state.search.channel, want);
            rt.state.run_search();
            assert_eq!(searches(&mut sent)[0].1.channel, want, "what the menu shows is what's searched");
        }
    }

    #[test]
    fn older_servers_have_no_search() {
        let (mut rt, _) = window(crate::members);
        rt.update(|s, _| s.servers[0].protocol = SEARCH_SINCE - 1);
        rt.frame(0.0);
        assert!(rt.find("chat/search").is_none());
        assert!(!rt.state.find_key(&mut Tx::default()));
    }

    #[test]
    fn excerpts_show_the_match() {
        let wanted = |w: &[&str]| w.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>();
        let marked = |e: &Excerpt| e.matches.iter().map(|r| e.text[r.clone()].to_owned()).collect::<Vec<_>>();
        let e = excerpt("Raid  night,\nthe afraid raiders", &wanted(&["raid"]), true);
        assert_eq!(e.text, "Raid night, the afraid raiders");
        assert_eq!(marked(&e), ["Raid", "raid"], "only at the start of words");
        assert_eq!(marked(&excerpt("a cat, A", &wanted(&["a"]), true)), ["a", "A"]);
        assert_eq!(marked(&excerpt("afraid", &wanted(&["raid"]), false)), ["raid"]);
        let long = format!("{} İstanbul ÉCLAIR 🔥 {}", "é ".repeat(300), "x ".repeat(300));
        let e = excerpt(&long, &wanted(&["éclair"]), true);
        assert_eq!(marked(&e), ["ÉCLAIR"]);
        assert!(e.text.starts_with('…') && e.text.ends_with('…'));
        assert_eq!(e.text.chars().count(), EXCERPT + 2);
        assert_eq!(excerpt("", &wanted(&["x"]), true).text, "");

        // Capitals whose small letters depend on how they're looked up.
        for word in ["İstanbul", "ΟΔΟΣ"] {
            let long = format!("{} {word} {}", "é ".repeat(300), "x ".repeat(300));
            for words in [false, true] {
                assert_eq!(marked(&excerpt(&long, &[plain(word)], words)), [word]);
            }
        }
        assert_eq!(plain("ΟΔΟΣ"), plain("οδος"));

        // The server finds words whatever their accents, written either way.
        let long = "x ".repeat(300) + "Café";
        assert_eq!(marked(&excerpt(&long, &wanted(&["cafe"]), true)), ["Café"]);
        assert_eq!(marked(&excerpt("cafe menu", &wanted(&["café"]), true)), ["cafe"]);
        let apart = excerpt("Re\u{301}sume\u{301}s, Cafe\u{301} menu", &wanted(&["résumé", "cafe"]), true);
        assert_eq!(marked(&apart), ["Re\u{301}sume\u{301}", "Cafe\u{301}"]);
        assert_eq!(marked(&excerpt("Ångström, ÖL", &wanted(&["angst", "ol"]), true)), ["Ångst", "ÖL"]);
        assert!(marked(&excerpt("Café", &wanted(&["cafe"]), false)).is_empty(), "nor is it found in direct messages");

        let hidden = Found::new(
            message(1, 1, "**the** ||raid boss|| <:owl:3> see fireside://a.example/message/1/2"),
            &SearchQuery { text: "the raid".into(), ..Default::default() },
            crate::reads::tests::connected().0.servers[0].links(),
        );
        assert_eq!(hidden.excerpt.text, "the [spoiler] :owl: see [message link]");
    }

    /// Your conversations are searched without a word to anyone about it.
    #[test]
    fn direct_messages_are_searched_here_only() {
        let (mut rt, mut sent) = window(crate::dms);
        sent();
        write(&mut rt, DM_INPUT, "RAID serv");
        press(&mut rt, Key::Enter);
        let hits = rt.state.dm_hits().unwrap();
        assert!(!hits.hits.is_empty());
        assert!(hits.hits.is_sorted_by(|a, b| a.sent_at >= b.sent_at), "newest first");
        let hit = &hits.hits[0];
        assert_ne!(rt.state.dms.selected.as_deref(), Some(hit.peer.as_str()));
        let row = format!("dms/hit-{}", crate::replies::dm_row_key(&hit.id));
        click(&mut rt, &row);
        assert_eq!(rt.state.dms.selected.as_deref(), Some(hit.peer.as_str()));
        assert!(rt.state.replies.flash.as_ref().is_some_and(|(key, _)| *key == crate::replies::dm_row_key(&hit.id)));
        assert_eq!(sent().len(), 0, "nothing left this device");

        // A message that arrives is found, and Escape brings the list back.
        let peer = hit.peer.clone();
        let mut c = rt.state.dms.conversations[&peer].clone();
        let m =
            DmMessage { id: [250; 16], body: "raid server's up".into(), sent_at: i64::MAX, ..c.messages[0].clone() };
        c.messages.push(m);
        rt.state.apply(Event::Dm(fireside_core::dm::DmEvent::Conversation(Box::new(c))));
        assert_eq!(rt.state.dm_hits().unwrap().hits[0].id, [250; 16]);
        click(&mut rt, DM_INPUT);
        press(&mut rt, Key::Escape);
        assert!(rt.state.dm_hits().is_none());
    }

    #[test]
    fn dm_searches_are_capped_and_take_symbols() {
        let mut c = {
            let mut s = crate::offline_state();
            crate::dms(&mut s);
            s.dms.current().unwrap().clone()
        };
        let m = c.messages[0].clone();
        c.messages = (0..150).map(|i| DmMessage { body: "all the same 🔥".into(), sent_at: i, ..m.clone() }).collect();
        let hits = search_dms([&c].into_iter(), "same");
        assert_eq!((hits.hits.len(), hits.more), (MAX_DM_HITS, true));
        assert_eq!(hits.hits[0].sent_at, 149);
        assert_eq!(search_dms([&c].into_iter(), "🔥").hits.len(), MAX_DM_HITS);
        assert!(search_dms([&c].into_iter(), "\"same all\"").hits.is_empty());
        assert!(search_dms([&c].into_iter(), "  ").hits.is_empty());
    }

    // -----------------------------------------------------------------------------------------
    // Links

    const FP: &str = "abababababababababababababababababababababababababababababababab";

    #[test]
    fn a_copied_link_opens_the_message() {
        let (mut rt, mut sent) = window(crate::members);
        rt.state.servers[0].bookmark.fingerprint = Some(FP.into());
        let link = rt.state.message_link(1, 50).unwrap();
        assert_eq!(link, format!("fireside://host0.example:7710/message/1/50?fp={FP}"));
        // From another server, and by another address for the same one.
        for link in [link.clone(), link.replace("host0.example:7710", "chat.example")] {
            rt.state.select(1);
            sent();
            assert!(rt.state.open_message_link(&link, &mut Tx::default()));
            assert_eq!((rt.state.selected, rt.state.page), (Some(0), Page::Server));
            assert_eq!(rt.state.error, None);
            let jump = ClientMsg::FetchHistoryAround { channel: 1, message: 50 };
            assert!(sent().iter().any(|c| matches!(c, Command::Send { server: 1, msg } if *msg == jump)));
        }
    }

    /// Links that lead nowhere say why, and nothing is joined, saved or connected to.
    #[test]
    fn links_never_join_a_server() {
        let (mut rt, mut sent) = window(crate::members);
        rt.state.servers[0].bookmark.fingerprint = Some(FP.into());
        sent();
        let open = |rt: &mut Runtime<State>, link: &str| {
            rt.state.error = None;
            assert!(rt.state.open_message_link(link, &mut Tx::default()), "{link}");
            rt.state.error.clone()
        };
        let other = FP.replace('a', "c");
        for link in [
            "fireside://elsewhere.example:7710/message/1/5".to_owned(),
            format!("fireside://elsewhere.example:7710/message/1/5?fp={other}&key=secret"),
            format!("fireside://host0.example:7710/message/1/5?fp={other}"),
            // Saved, but not connected.
            "fireside://host2.example:7710/message/1/5".to_owned(),
        ] {
            assert!(open(&mut rt, &link).is_some(), "{link}");
        }
        assert_eq!(rt.state.servers.len(), 3);
        assert_eq!(rt.state.servers[0].bookmark.fingerprint.as_deref(), Some(FP), "still the certificate we trust");
        assert_eq!(rt.state.selected, Some(0));
        assert_eq!(sent().len(), 0);

        // A channel that's hidden, or isn't there: the same words, and the server isn't asked.
        assert_eq!(open(&mut rt, "fireside://host0.example:7710/message/9999/5"), None);
        assert!(rt.state.servers[0].notice.is_some());
        assert_eq!(sent().len(), 0);

        // Invites aren't message links, however they're written.
        assert!(!rt.state.open_message_link("fireside://elsewhere.example:7710?key=x", &mut Tx::default()));
    }

    #[test]
    fn a_link_pasted_where_you_join_or_search_opens() {
        let link = "fireside://host0.example:7710/message/1/77";
        let jumps = |sent: &mut Sent| {
            let jump = ClientMsg::FetchHistoryAround { channel: 1, message: 77 };
            sent().iter().filter(|c| matches!(c, Command::Send { server: 1, msg } if *msg == jump)).count()
        };
        let (mut rt, mut sent) = window(crate::members);
        click(&mut rt, "chat/search");
        rt.state.search.text = TextEdit::new(link);
        click(&mut rt, "search/go");
        assert_eq!(jumps(&mut sent), 1);

        rt.state.page = Page::Add;
        rt.frame(0.0);
        rt.state.add_input = TextEdit::new(link);
        click(&mut rt, "add/connect");
        assert_eq!(rt.state.page, Page::Server);
        assert_eq!(jumps(&mut sent), 1);

        rt.state.page = Page::Add;
        rt.frame(0.0);
        rt.state.add_input = TextEdit::new("fireside://elsewhere.example:7710/message/1/77");
        click(&mut rt, "add/connect");
        assert!(rt.state.add_error.is_some());
        assert_eq!(rt.state.servers.len(), 3);
        assert!(!sent().iter().any(|c| matches!(c, Command::Connect { .. })));
    }

    /// Something like a link to a message doesn't join, save or redeem anything, from the Join page
    /// or as the invite the app starts with. An invite still does.
    #[test]
    fn broken_links_never_join_a_server() {
        for link in [
            "fireside://elsewhere.example/message/1/2/",
            "fireside://elsewhere.example/message/1/2/?key=tok",
            "fireside://host0.example:7710/message/1/2/?key=tok",
            "fireside://elsewhere.example/message/1/2?fp=nothex&key=tok",
            "elsewhere.example/message/1/2?key=tok",
        ] {
            let (mut rt, mut sent) = window(crate::members);
            rt.state.open_add();
            rt.state.add_input = TextEdit::new(link);
            sent();
            rt.frame(0.0);
            click(&mut rt, "add/connect");
            assert!(rt.state.add_error.is_some(), "{link}");
            rt.state.add_startup_invite(link);
            assert_eq!(rt.state.servers.len(), 3, "{link}");
            assert!(rt.state.servers.iter().all(|s| s.pending_key.is_none()), "{link}");
            assert_eq!(sent().len(), 0, "{link}");
        }
        let invite = "fireside://elsewhere.example:7710?key=tok";
        let (mut rt, mut sent) = window(crate::members);
        rt.state.add_startup_invite(invite);
        assert_eq!(rt.state.servers[3].pending_key.as_deref(), Some("tok"));
        rt.state.servers.pop();
        rt.state.open_add();
        rt.state.add_input = TextEdit::new(invite);
        rt.frame(0.0);
        click(&mut rt, "add/connect");
        assert_eq!(rt.state.servers.len(), 4);
        assert!(sent().iter().any(|c| matches!(c, Command::Connect { .. })));
    }

    #[test]
    fn labels_say_where_a_link_leads() {
        let (rt, _) = window(crate::members);
        let label = |url: &str, here| rt.state.message_link_label(url, here).unwrap();
        let here = "fireside://host0.example:7710/message/1/5";
        assert_eq!(label(here, Some(1)), "#general \u{203a} message");
        assert_eq!(label(here, None), "Night Owls #general \u{203a} message");
        assert_eq!(label("fireside://host0.example:7710/message/999/5", Some(1)), "message", "says nothing of it");
        assert_eq!(label("fireside://x.example/message/1/5", Some(1)), "message on x.example");
        assert_eq!(rt.state.message_link_label("https://x.example", None), None);
    }
}
