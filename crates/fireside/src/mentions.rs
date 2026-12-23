//! The list of messages that mention you on a server, however long ago and whether or not you
//! were connected (see [`fireside_proto::reads`]): the panel the `@` in the channel header opens.
//! Drawing is in `ui/mentions.rs`.

use fireside_core::Command;
use fireside_proto::{Channel, ClientMsg, MassMention, MessageId, SearchQuery, ServerMsg, TextMessage};

use crate::search::Found;
use crate::state::{Server, State, Status};

#[derive(Default)]
pub struct MentionsUi {
    /// Bookmark id of the server whose panel is open. The rest is about that server.
    pub open: Option<u64>,
    /// Only those that were unread when the list was fetched. They stay as you read them, so the
    /// list doesn't shift under you.
    pub unread_only: bool,
    /// Newest first, once fetched.
    pub list: Option<Vec<Found>>,
    /// Where the next page starts, if there is one.
    pub next: Option<MessageId>,
    /// The page that has been asked for and not answered: the request's id, and where it starts.
    waiting: Option<(u32, Option<MessageId>)>,
    /// The last request's id. Kept as the panel closes, so no answer is taken for a later one's.
    pub(crate) asked: u32,
    /// What became of messages while `waiting`, which the answer may not know: they mention you, or
    /// (`None`) are deleted or don't any more.
    since: Vec<(MessageId, Option<Found>)>,
}

impl MentionsUi {
    pub fn loading_more(&self) -> bool {
        self.waiting.is_some_and(|(_, before)| before.is_some())
    }

    /// `message` mentions you (`Some`, as it is now), or doesn't (any more).
    fn set(&mut self, message: MessageId, now: Option<Found>) {
        if self.waiting.is_some() {
            self.since.retain(|(id, _)| *id != message);
            self.since.push((message, now.clone()));
        }
        self.show(message, now);
    }

    fn show(&mut self, message: MessageId, now: Option<Found>) {
        let Some(list) = &mut self.list else { return };
        let at = list.partition_point(|f| f.message.id > message);
        let there = list.get(at).is_some_and(|f| f.message.id == message);
        match now {
            Some(now) if there => list[at] = now,
            // Further back than the list goes, it comes with its page.
            Some(now) if self.next.is_none_or(|next| message > next) => list.insert(at, now),
            None if there => drop(list.remove(at)),
            _ => {}
        }
    }
}

fn found(message: TextMessage, server: &Server) -> Found {
    Found::new(message, &SearchQuery::default(), server.links())
}

impl State {
    /// Whether the panel shows: it's open for the server in front of you.
    pub fn mentions_open(&self) -> bool {
        self.current().is_some_and(|s| self.mentions.open == Some(s.bookmark.id) && s.keeps_reads())
    }

    /// The `@` in the channel header.
    pub fn toggle_mentions(&mut self) {
        if self.mentions_open() {
            return self.close_mentions();
        }
        let Some(id) = self.current().filter(|s| s.keeps_reads()).map(|s| s.bookmark.id) else { return };
        self.close_search();
        self.close_pins();
        self.mentions = MentionsUi { open: Some(id), asked: self.mentions.asked, ..Default::default() };
        self.fetch_mentions(None);
    }

    pub fn close_mentions(&mut self) {
        self.mentions = MentionsUi { asked: self.mentions.asked, ..Default::default() };
    }

    pub fn set_mentions_unread(&mut self, unread_only: bool) {
        if self.mentions.unread_only != unread_only {
            self.mentions.unread_only = unread_only;
            self.reload_mentions();
        }
    }

    fn reload_mentions(&mut self) {
        self.mentions.list = None;
        self.mentions.next = None;
        self.fetch_mentions(None);
    }

    /// "Show more" under the list.
    pub fn more_mentions(&mut self) {
        if self.mentions.waiting.is_none()
            && let Some(next) = self.mentions.next
        {
            self.fetch_mentions(Some(next));
        }
    }

    /// Asks for a page, if the server is there to ask: once it's back, the list is fetched anew. A
    /// server that keeps no list (it was swapped for an older one) closes the panel.
    fn fetch_mentions(&mut self, before: Option<MessageId>) {
        let Some(server) = self.mentions.open else { return };
        match self.servers.iter().find(|s| s.bookmark.id == server) {
            Some(s) if s.keeps_reads() => {}
            Some(s) if s.status != Status::Online => return,
            _ => return self.close_mentions(),
        }
        let ui = &mut self.mentions;
        ui.asked = ui.asked.wrapping_add(1);
        ui.waiting = Some((ui.asked, before));
        ui.since.clear();
        let msg = ClientMsg::FetchMentions { id: ui.asked, before, unread_only: ui.unread_only };
        self.command(Command::Send { server, msg });
    }

    /// Everything unread on the server at `index` (or in one of its channels) was marked read.
    pub(crate) fn mentions_marked(&mut self, index: usize) {
        if self.mentions.open == Some(self.servers[index].bookmark.id) && self.mentions.unread_only {
            self.reload_mentions();
        }
    }

    /// Before the server at `index` applies `msg`: pages of the list, and changes to what's on it.
    pub(crate) fn mentions_saw(&mut self, index: usize, msg: &ServerMsg) {
        let server = &mut self.servers[index];
        let ui = &mut self.mentions;
        if ui.open != Some(server.bookmark.id) {
            return;
        }
        match msg {
            ServerMsg::Mentions { id, messages, next } => {
                let Some((_, before)) = ui.waiting.take_if(|(asked, _)| asked == id) else { return };
                // Only from channels we can see, as anywhere else.
                let page: Vec<Found> = messages
                    .iter()
                    .filter(|m| server.channel(m.channel).is_some())
                    .map(|m| found(m.clone(), server))
                    .collect();
                // The server knows which `@here`s reached you, so they're highlighted in the chat
                // too, as if this device had been there.
                let here = page.iter().filter(|f| f.message.mass == Some(MassMention::Here));
                server.here_live.extend(here.map(|f| f.message.id));
                ui.next = *next;
                match &mut ui.list {
                    Some(list) if before.is_some() => {
                        let last = list.last().map_or(MessageId::MAX, |f| f.message.id);
                        list.extend(page.into_iter().filter(|f| f.message.id < last));
                    }
                    list => *list = Some(page),
                }
                for (message, now) in std::mem::take(&mut ui.since) {
                    ui.show(message, now);
                }
            }
            ServerMsg::MessageDeleted { message, .. } => ui.set(*message, None),
            ServerMsg::MessageEdited(edited) => {
                let listed = ui.list.iter().flatten().any(|f| f.message.id == edited.id);
                // One that's read stays on the unread list, but isn't added to it.
                let fits = listed || !ui.unread_only || server.reads.is_new(edited.channel, edited.id);
                ui.set(edited.id, (server.mentions_me(edited) && fits).then(|| found(edited.clone(), server)));
            }
            _ => {}
        }
    }

    /// A message that mentions you arrived on the server at `index`.
    pub(crate) fn mentioned(&mut self, index: usize, message: &TextMessage) {
        let server = &self.servers[index];
        if self.mentions.open == Some(server.bookmark.id) {
            self.mentions.set(message.id, Some(found(message.clone(), server)));
        }
    }

    /// The channels you can see on `server`, or your roles there, changed: the list is no longer
    /// right. Nothing stays of channels that are gone, even until the new one arrives.
    pub(crate) fn mentions_changed(&mut self, server: u64, channels: &[Channel]) {
        if self.mentions.open != Some(server) {
            return;
        }
        if let Some(list) = &mut self.mentions.list {
            list.retain(|f| channels.iter().any(|c| c.id == f.message.channel));
        }
        self.fetch_mentions(None);
    }

    /// A server went away: an answer still on its way won't come.
    pub(crate) fn mentions_reset(&mut self, server: u64) {
        if self.mentions.open == Some(server) {
            self.mentions.waiting = None;
            self.mentions.since.clear();
        }
    }
}

impl Server {
    /// Unread mentions of you across its channels.
    pub fn ping_total(&self) -> u32 {
        self.reads.mention_total()
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::{Event, ServerEvent};
    use fireside_proto::{MessageId, READS_SINCE};

    use super::*;
    use crate::reads::tests::{ME, apply, connected, text};

    fn ping(channel: i64, id: MessageId) -> TextMessage {
        TextMessage { pings: vec![ME.into()], ..text(channel, id, "Wren") }
    }

    /// Answers the last request.
    fn page(s: &mut State, ids: &[MessageId], next: Option<MessageId>) {
        answer(s, s.mentions.asked, ids, next);
    }

    fn answer(s: &mut State, id: u32, ids: &[MessageId], next: Option<MessageId>) {
        let messages = ids.iter().map(|id| ping(2, *id)).collect();
        apply(s, ServerMsg::Mentions { id, messages, next });
    }

    /// `(before, unread_only)` of the lists asked for.
    fn asked(sent: Vec<ClientMsg>) -> Vec<(Option<MessageId>, bool)> {
        let asked = |m| match m {
            ClientMsg::FetchMentions { before, unread_only, .. } => Some((before, unread_only)),
            _ => None,
        };
        sent.into_iter().filter_map(asked).collect()
    }

    fn listed(s: &State) -> Vec<MessageId> {
        s.mentions.list.iter().flatten().map(|f| f.message.id).collect()
    }

    #[test]
    fn the_list_comes_in_pages_and_follows_whats_new() {
        let (mut s, mut sent) = connected();
        s.toggle_mentions();
        assert!(s.mentions_open() && !s.search_open());
        assert_eq!(asked(sent()), [(None, false)]);
        page(&mut s, &[90, 80], Some(80));
        s.more_mentions();
        s.more_mentions();
        assert_eq!(asked(sent()), [(Some(80), false)], "asked once");
        page(&mut s, &[70], None);
        assert_eq!(listed(&s), [90, 80, 70]);

        apply(&mut s, ServerMsg::Text(ping(2, 101)));
        apply(&mut s, ServerMsg::Text(text(2, 102, "Wren")));
        assert_eq!(listed(&s), [101, 90, 80, 70]);
        apply(&mut s, ServerMsg::MessageDeleted { channel: 2, message: 80 });
        // Edited so it doesn't mention you any more.
        apply(&mut s, ServerMsg::MessageEdited(text(2, 70, "Wren")));
        assert_eq!(listed(&s), [101, 90]);

        s.set_mentions_unread(true);
        assert!(s.mentions.list.is_none());
        page(&mut s, &[101], None);
        assert_eq!(listed(&s), [101]);
        sent();
        s.mark_all_read(0, None);
        assert_eq!(asked(sent()), [(None, true)]);
    }

    #[test]
    fn an_answer_to_an_earlier_request_is_dropped() {
        let (mut s, mut sent) = connected();
        s.toggle_mentions();
        s.set_mentions_unread(true);
        let first = s.mentions.asked;
        // Asked the same again, for a different answer: after marking everything read, then after
        // closing and opening the panel.
        s.mark_all_read(0, None);
        let second = s.mentions.asked;
        answer(&mut s, first, &[90], None);
        assert!(s.mentions.list.is_none());
        s.close_mentions();
        s.toggle_mentions();
        s.set_mentions_unread(true);
        answer(&mut s, second, &[90], None);
        assert!(s.mentions.list.is_none());
        page(&mut s, &[], None);
        assert!(listed(&s).is_empty());
        assert!(s.mentions.list.is_some());
        assert_eq!(asked(sent()), [(None, false), (None, true), (None, true), (None, false), (None, true)]);
    }

    #[test]
    fn whats_new_while_a_page_loads_is_on_it() {
        let (mut s, _) = connected();
        s.toggle_mentions();
        apply(&mut s, ServerMsg::Text(ping(2, 101)));
        apply(&mut s, ServerMsg::MessageDeleted { channel: 2, message: 90 });
        apply(&mut s, ServerMsg::MessageEdited(text(2, 85, "Wren")));
        apply(&mut s, ServerMsg::MessageEdited(ping(2, 40)));
        // Counted before any of that.
        page(&mut s, &[90, 85, 80], Some(80));
        assert_eq!(listed(&s), [101, 80]);

        s.more_mentions();
        apply(&mut s, ServerMsg::Text(ping(2, 102)));
        apply(&mut s, ServerMsg::MessageDeleted { channel: 2, message: 70 });
        page(&mut s, &[70, 40], None);
        assert_eq!(listed(&s), [102, 101, 80, 40]);

        // The list from before stays while a new one is on its way.
        s.mentions_changed(s.servers[0].bookmark.id, &s.servers[0].channels.clone());
        apply(&mut s, ServerMsg::Text(ping(2, 103)));
        page(&mut s, &[102, 101, 80, 40], None);
        assert_eq!(listed(&s), [103, 102, 101, 80, 40]);
    }

    #[test]
    fn an_edit_that_mentions_you_is_listed() {
        let (mut s, _) = connected();
        s.toggle_mentions();
        page(&mut s, &[90, 80], Some(80));
        apply(&mut s, ServerMsg::MessageEdited(ping(2, 85)));
        assert_eq!(listed(&s), [90, 85, 80]);
        // That one comes with its page.
        apply(&mut s, ServerMsg::MessageEdited(ping(2, 70)));
        assert_eq!(listed(&s), [90, 85, 80]);

        // Among the unread, only if it is.
        s.set_mentions_unread(true);
        page(&mut s, &[], None);
        apply(&mut s, ServerMsg::MessageEdited(ping(2, 85)));
        assert!(listed(&s).is_empty());
        apply(&mut s, ServerMsg::Text(text(2, 101, "Wren")));
        apply(&mut s, ServerMsg::MessageEdited(ping(2, 101)));
        assert_eq!(listed(&s), [101]);
    }

    #[test]
    fn nothing_stays_of_a_channel_you_can_no_longer_see() {
        let (mut s, mut sent) = connected();
        s.toggle_mentions();
        page(&mut s, &[90], None);
        let before = s.mentions.asked;
        sent();
        let left = s.servers[0].channels.iter().filter(|c| c.id != 2).cloned().collect();
        apply(&mut s, ServerMsg::ChannelsUpdated(left));
        assert!(listed(&s).is_empty());
        assert_eq!(asked(sent()), [(None, false)]);
        // Answers from just before.
        answer(&mut s, before, &[90], None);
        page(&mut s, &[90], None);
        assert!(listed(&s).is_empty());
    }

    #[test]
    fn here_from_while_this_device_was_off_is_highlighted_in_the_chat_too() {
        let (mut s, _) = connected();
        let here = TextMessage { mass: Some(MassMention::Here), ..text(2, 95, "Wren") };
        assert!(!s.servers[0].mentions_me(&here));
        s.toggle_mentions();
        let id = s.mentions.asked;
        apply(&mut s, ServerMsg::Mentions { id, messages: vec![here.clone()], next: None });
        assert!(s.servers[0].mentions_me(&here));
    }

    #[test]
    fn coming_back_to_an_older_server_closes_the_panel() {
        let (mut s, mut sent) = connected();
        s.toggle_mentions();
        page(&mut s, &[90], None);
        sent();
        let server = &s.servers[0];
        let id = server.bookmark.id;
        let back = |version| ServerEvent::Connected {
            version,
            session: server.session.unwrap(),
            info: server.info.clone().unwrap(),
            roles: server.roles.clone(),
            channels: server.channels.clone(),
            users: server.users.clone(),
            categories: server.categories.clone(),
        };
        let (older, same) = (back(READS_SINCE - 1), back(READS_SINCE));
        let happens = |s: &mut State, event| s.apply(Event::Server { server: id, event });
        happens(&mut s, ServerEvent::Disconnected { reason: "lost".into() });
        // Nothing goes out while it's away.
        s.set_mentions_unread(true);
        s.mark_all_read(0, None);
        assert_eq!(asked(sent()), []);
        happens(&mut s, same);
        assert_eq!(asked(sent()), [(None, true)]);

        happens(&mut s, ServerEvent::Disconnected { reason: "lost".into() });
        happens(&mut s, older);
        assert!(!s.mentions_open() && s.mentions.open.is_none());
        s.mark_all_read(0, None);
        s.reads_due(&mut rune::Tx::default());
        let new = |m: &ClientMsg| {
            matches!(m, ClientMsg::FetchMentions { .. } | ClientMsg::FetchReadState | ClientMsg::MarkRead { .. })
        };
        assert!(!sent().iter().any(new));
    }

    #[test]
    fn only_offered_where_the_server_keeps_it() {
        let (mut s, mut sent) = connected();
        s.servers[0].protocol = fireside_proto::READS_SINCE - 1;
        s.toggle_mentions();
        assert!(!s.mentions_open());
        assert_eq!(sent(), []);
    }
}
