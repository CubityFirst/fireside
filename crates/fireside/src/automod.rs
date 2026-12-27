//! AutoMod (see [`fireside_proto::automod`]): the messages waiting for a moderator, which show in
//! the chat where they'd go, and the list of words in server settings. The server decides who gets
//! to see either. Drawing lives in `ui/automod.rs`.

use std::collections::{BTreeMap, HashSet};

use fireside_core::Command;
use fireside_proto::automod::{self, HeldMessage, HeldOutcome, HeldReview, MAX_WORDS};
use fireside_proto::{AdminAction, ChannelId, ClientMsg, MessageId, Permissions, ServerMsg, TextMessage};
use rune::{TextEdit, Tx};

use crate::state::{Page, Server, ServerTab, State, Status};

/// A channel's newest page of history is this long if there's more.
const HISTORY_PAGE: usize = 50;

/// What a server's AutoMod has told you.
#[derive(Default)]
pub struct Automod {
    /// Waiting for a moderator, by id: yours, and with Delete messages everyone's.
    held: BTreeMap<MessageId, HeldMessage>,
    /// Those you've decided about, until the server answers.
    deciding: HashSet<MessageId>,
    /// Approved, and about to arrive as messages.
    released: HashSet<MessageId>,
    pub words: Words,
}

/// The list of words, once its tab has asked for it.
#[derive(Default)]
pub struct Words {
    /// `None` until it's here.
    pub list: Option<Vec<String>>,
    loading: bool,
    /// The server refused to send it. Stays until it's asked for again.
    pub failed: bool,
}

impl Automod {
    /// Follows the server's messages. The review of a message, if one has just been decided about.
    pub fn saw(&mut self, msg: &ServerMsg) -> Option<HeldReview> {
        match msg {
            ServerMsg::HeldMessages(list) => {
                self.held = list.iter().map(|h| (h.message.id, h.clone())).collect();
                self.deciding.clear();
            }
            ServerMsg::MessageHeld(held) => {
                self.held.insert(held.message.id, held.clone());
            }
            ServerMsg::HeldReviewed(review) => {
                self.held.remove(&review.message);
                self.deciding.remove(&review.message);
                if review.outcome == HeldOutcome::Approved {
                    self.released.insert(review.message);
                }
                return Some(review.clone());
            }
            ServerMsg::Text(m) => {
                self.released.remove(&m.id);
            }
            ServerMsg::ChannelsUpdated(channels) => {
                self.held.retain(|_, h| channels.iter().any(|c| c.id == h.message.channel));
            }
            ServerMsg::AutomodWords(list) => {
                self.words = Words { list: Some(list.clone()), loading: false, failed: false };
            }
            // Errors don't say what they're about. If it was something else, the list still comes.
            ServerMsg::Error { .. } if self.words.loading => {
                (self.words.loading, self.words.failed) = (false, true);
            }
            _ => {}
        }
        None
    }

    /// Whether message `id` was held until just now. It's not the answer to something just sent.
    pub fn was_held(&self, id: MessageId) -> bool {
        self.released.contains(&id)
    }

    /// Whether you've decided about message `id`, and the server hasn't answered.
    pub fn is_deciding(&self, id: MessageId) -> bool {
        self.deciding.contains(&id)
    }

    /// Everything waiting, whether or not it shows.
    pub fn messages(&self) -> impl Iterator<Item = &TextMessage> {
        self.held.values().map(|h| &h.message)
    }
}

impl Server {
    /// Whether you decide about messages held in `channel`.
    pub fn moderates(&self, channel: ChannelId) -> bool {
        self.can(Permissions::DELETE_MESSAGES)
            && self.can_in(channel, Permissions::VIEW_CHANNELS)
            && self.supports(automod::SINCE)
    }

    /// Messages waiting in `channel` that you may see, oldest first.
    pub fn held_in(&self, channel: ChannelId) -> impl Iterator<Item = &HeldMessage> {
        let moderates = self.moderates(channel);
        let here = self.automod.held.values().filter(move |h| h.message.channel == channel);
        here.filter(move |h| moderates || self.is_my_uid(&h.message.author_uid))
    }

    /// How many messages in `channel` are waiting for you to decide.
    pub fn to_review(&self, channel: ChannelId) -> usize {
        if self.moderates(channel) { self.held_in(channel).count() } else { 0 }
    }

    /// Whether held message `id` has its place among the messages loaded in `channel`: it's not
    /// older than them, or newer with a gap between. `at_start` is whether they're from the first on.
    fn has_place_for(&self, id: MessageId, channel: ChannelId, at_start: bool) -> bool {
        let Some(list) = self.messages.get(&channel) else { return false };
        let detached = self.detached.contains_key(&channel);
        let (Some(first), Some(last)) = (list.first(), list.last()) else { return !detached };
        let whole = at_start || (!detached && list.len() < HISTORY_PAGE);
        (whole || id > first.id) && (!detached || id < last.id)
    }
}

impl State {
    /// The held messages that show in `channel` of the server in front of you, oldest first: those
    /// whose place among the messages is loaded.
    pub fn held_shown<'a>(&self, server: &'a Server, channel: ChannelId) -> Vec<&'a HeldMessage> {
        let start = self.at_start();
        server.held_in(channel).filter(|h| server.has_place_for(h.message.id, channel, start)).collect()
    }

    /// Asks what's waiting, after connecting and whenever what you may see could have changed.
    pub(crate) fn fetch_held(&mut self, index: usize) {
        let server = &self.servers[index];
        if server.status == Status::Online && server.supports(automod::SINCE) {
            self.command(Command::Send { server: server.bookmark.id, msg: ClientMsg::FetchHeld });
        }
    }

    /// Approves a held message or declines it. Declining your own takes it back.
    pub fn review_held(&mut self, message: MessageId, approve: bool) {
        let Some(server) = self.current_mut() else { return };
        if server.status == Status::Online && server.automod.deciding.insert(message) {
            self.send(ClientMsg::ReviewHeld { message, approve });
        }
    }

    /// Goes to the oldest message waiting in the channel on screen, however far back that is.
    pub fn jump_to_held(&mut self, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let Some(channel) = server.text_channel else { return };
        let Some(oldest) = server.held_in(channel).next().map(|h| h.message.id) else { return };
        if server.has_place_for(oldest, channel, self.at_start()) {
            self.flash_held(oldest, tx);
        } else {
            self.jump_near(channel, oldest, tx);
        }
    }

    // -----------------------------------------------------------------------------------------
    // The list of words

    /// Asks for the list if its tab is waiting for it, and forgets one you may not see. Called
    /// whenever either could have changed.
    pub fn sync_words(&mut self, index: usize) {
        let on_tab = self.selected == Some(index) && self.page == Page::ServerSettings(ServerTab::Automod);
        let server = &mut self.servers[index];
        let words = &server.automod.words;
        let asked = words.list.is_some() || words.loading || words.failed;
        if !server.can_open_tab(ServerTab::Automod) {
            server.automod.words = Words::default();
        } else if on_tab && !asked {
            self.fetch_words(index);
        }
    }

    pub fn fetch_words(&mut self, index: usize) {
        let server = &mut self.servers[index];
        if server.status != Status::Online || server.automod.words.loading {
            return;
        }
        (server.automod.words.loading, server.automod.words.failed) = (true, false);
        let server = server.bookmark.id;
        self.command(Command::Send { server, msg: ClientMsg::FetchAutomodWords });
    }

    /// Puts what's typed on the list: one word or phrase, or several with commas between.
    pub fn add_words(&mut self) {
        let Some(have) = self.current().and_then(|s| s.automod.words.list.clone()) else { return };
        let form = self.form_mut();
        let typed = form.automod_word.text.split([',', '\n']).filter(|w| !w.trim().is_empty());
        let mut add: Vec<String> = Vec::new();
        for word in typed {
            match automod::clean_word(word) {
                Ok(word) if have.contains(&word) || add.contains(&word) => {}
                Ok(word) => add.push(word),
                Err(why) => {
                    form.notice = Some(format!("\u{201c}{}\u{201d} can't be added: {why}.", word.trim()));
                    return;
                }
            }
        }
        if have.len() + add.len() > MAX_WORDS {
            form.notice = Some(format!("The list can have at most {MAX_WORDS} words and phrases."));
            return;
        }
        form.automod_word = TextEdit::new("");
        if !add.is_empty() {
            self.admin(AdminAction::ChangeAutomodWords { add, remove: Vec::new() });
        }
    }

    pub fn remove_word(&mut self, word: String) {
        self.admin(AdminAction::ChangeAutomodWords { add: Vec::new(), remove: vec![word] });
    }
}

#[cfg(test)]
mod tests {
    use fireside_proto::{PROTOCOL_VERSION, Role};
    use rune::{Env, Runtime};

    use super::*;
    use crate::test_support::{click, says};

    const ME: &str = "ember";

    /// The demo server with messages 10, 20 and 30 in #general, you with `roles` on it, and what's
    /// sent to it.
    fn window(version: u32, roles: &[fireside_proto::RoleId]) -> (Runtime<State>, impl FnMut() -> Vec<ClientMsg>) {
        let mut s = crate::offline_state();
        crate::members(&mut s);
        crate::set_roles(&mut s, crate::demo_roles(), roles);
        s.servers[0].protocol = version;
        let messages = [10, 20, 30].map(|id| crate::chat_message(id, "Moss", id, "hello", None)).to_vec();
        s.servers[0].messages.insert(1, messages);
        let (core, mut commands) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 1400.0), Env::new(true, 1.0));
        rt.frame(0.0);
        let mut sent = move || {
            std::iter::from_fn(|| commands.try_recv().ok())
                .filter_map(|c| match c {
                    Command::Send { msg, .. } => Some(msg),
                    _ => None,
                })
                .filter(|m| !matches!(m, ClientMsg::MarkRead { .. }))
                .collect()
        };
        sent();
        (rt, sent)
    }

    fn held(id: MessageId, nick: &str, channel: ChannelId) -> HeldMessage {
        let message = TextMessage { channel, ..crate::chat_message(id, nick, id, "a bad word", None) };
        HeldMessage { message, words: vec!["bad".into()] }
    }

    fn reviewed(rt: &mut Runtime<State>, of: &HeldMessage, outcome: HeldOutcome) {
        let (channel, message, author_uid) = (of.message.channel, of.message.id, of.message.author_uid.clone());
        says(rt, ServerMsg::HeldReviewed(HeldReview { channel, message, author_uid, outcome }));
    }

    /// How far down `key` is.
    fn top(rt: &Runtime<State>, key: &str) -> f32 {
        rt.find(key).unwrap_or_else(|| panic!("{key} is shown")).1
    }

    fn typed(rt: &mut Runtime<State>, words: &str) {
        rt.update(|s, _| s.form_mut().automod_word = TextEdit::new(words));
        click(rt, "automod/add");
    }

    #[test]
    fn a_moderator_finds_it_in_its_place_and_approves_it() {
        let (mut rt, mut sent) = window(PROTOCOL_VERSION, &[crate::MODERATOR]);
        let waiting = held(15, "kestrel", 1);
        says(&mut rt, ServerMsg::MessageHeld(waiting.clone()));
        says(&mut rt, ServerMsg::MessageHeld(held(35, "kestrel", 1)));
        assert!(top(&rt, "msg-10") < top(&rt, "held-15") && top(&rt, "held-15") < top(&rt, "msg-20"));
        assert!(top(&rt, "msg-30") < top(&rt, "held-35"));
        assert!(rt.find("channel-1/held").is_some() && rt.find("chat/held-bar").is_none());

        click(&mut rt, "held-15/approve");
        assert_eq!(sent(), [ClientMsg::ReviewHeld { message: 15, approve: true }]);
        rt.click("held-15/decline");
        rt.frame(1.0);
        assert_eq!(sent(), [], "it's been decided about");

        reviewed(&mut rt, &waiting, HeldOutcome::Approved);
        says(&mut rt, ServerMsg::Text(waiting.message));
        assert!(rt.find("held-15").is_none());
        let ids: Vec<_> = rt.state.servers[0].messages[&1].iter().map(|m| m.id).collect();
        assert_eq!(ids, [10, 15, 20, 30]);
        assert!(rt.state.servers[0].automod.released.is_empty());
    }

    #[test]
    fn declining_takes_it_away() {
        let (mut rt, mut sent) = window(PROTOCOL_VERSION, &[crate::MODERATOR]);
        let waiting = held(15, "kestrel", 1);
        says(&mut rt, ServerMsg::HeldMessages(vec![waiting.clone()]));
        click(&mut rt, "held-15/decline");
        assert_eq!(sent(), [ClientMsg::ReviewHeld { message: 15, approve: false }]);
        reviewed(&mut rt, &waiting, HeldOutcome::Declined);
        assert!(rt.find("held-15").is_none() && rt.find("channel-1/held").is_none());
        assert!(rt.state.servers[0].notice.is_none(), "only its author is told");
    }

    #[test]
    fn its_author_can_take_it_back_and_hears_of_a_refusal() {
        let (mut rt, mut sent) = window(PROTOCOL_VERSION, &[]);
        let mine = HeldMessage { words: Vec::new(), ..held(35, ME, 1) };
        says(&mut rt, ServerMsg::MessageHeld(mine.clone()));
        assert!(rt.find("held-35/approve").is_none() && rt.find("held-35/decline").is_none());
        assert!(rt.find("channel-1/held").is_none(), "nothing for you to decide");
        click(&mut rt, "held-35/withdraw");
        assert_eq!(sent(), [ClientMsg::ReviewHeld { message: 35, approve: false }]);
        reviewed(&mut rt, &mine, HeldOutcome::Removed);
        assert!(rt.state.servers[0].notice.is_none());

        says(&mut rt, ServerMsg::MessageHeld(mine.clone()));
        reviewed(&mut rt, &mine, HeldOutcome::Declined);
        assert_eq!(rt.state.servers[0].notice.as_deref(), Some("A moderator declined your message in #general."));
    }

    #[test]
    fn someone_timed_out_only_sees_their_own_wait() {
        let (mut rt, mut sent) = window(PROTOCOL_VERSION, &[crate::MODERATOR]);
        says(&mut rt, ServerMsg::HeldMessages(vec![held(15, "kestrel", 1), held(25, ME, 1)]));
        click(&mut rt, "held-15/approve");
        assert!(rt.state.servers[0].automod.is_deciding(15));
        sent();
        let own = fireside_proto::timeouts::OwnTimeout { left_secs: 60, reason: String::new() };
        says(&mut rt, ServerMsg::TimedOut(Some(own)));
        assert_eq!(sent(), [ClientMsg::FetchHeld]);
        assert!(rt.find("held-15").is_none() && rt.find("channel-1/held").is_none());
        assert!(rt.find("held-25").is_some() && rt.find("held-25/withdraw").is_none());
        says(&mut rt, ServerMsg::HeldMessages(vec![held(25, ME, 1)]));
        // What came meanwhile is asked for once it's over, and what the server refused is there again.
        says(&mut rt, ServerMsg::TimedOut(None));
        assert!(sent().contains(&ClientMsg::FetchHeld));
        says(&mut rt, ServerMsg::HeldMessages(vec![held(15, "kestrel", 1), held(16, "kestrel", 1), held(25, ME, 1)]));
        click(&mut rt, "held-15/approve");
        assert_eq!(sent(), [ClientMsg::ReviewHeld { message: 15, approve: true }]);
        assert!(rt.find("held-16/approve").is_some() && rt.find("held-25/decline").is_some());
    }

    #[test]
    fn losing_the_permission_hides_other_peoples() {
        let (mut rt, mut sent) = window(PROTOCOL_VERSION, &[crate::MODERATOR]);
        says(&mut rt, ServerMsg::HeldMessages(vec![held(15, "kestrel", 1), held(25, ME, 1)]));
        let roles: Vec<Role> = crate::demo_roles()
            .into_iter()
            .map(|r| if r.id == crate::MODERATOR { Role { permissions: Permissions::NONE, ..r } } else { r })
            .collect();
        says(&mut rt, ServerMsg::RolesUpdated(roles));
        assert!(rt.find("held-15").is_none() && rt.find("held-25/withdraw").is_some());
        assert!(rt.find("channel-1/held").is_none());
        // The server says who sees which channels after any change to roles.
        let channels = rt.state.servers[0].channels.clone();
        says(&mut rt, ServerMsg::ChannelsUpdated(channels));
        assert!(sent().contains(&ClientMsg::FetchHeld), "what you may see could have changed");
    }

    #[test]
    fn one_further_back_has_a_way_there() {
        let (mut rt, mut sent) = window(PROTOCOL_VERSION, &[crate::MODERATOR]);
        let page = (101..=150).map(|id| crate::chat_message(id, "Moss", id, "hello", None)).collect();
        rt.state.servers[0].messages.insert(1, page);
        says(&mut rt, ServerMsg::HeldMessages(vec![held(15, "kestrel", 1)]));
        assert!(rt.find("held-15").is_none(), "its place isn't loaded");
        click(&mut rt, "chat/held-show");
        assert_eq!(sent(), [ClientMsg::FetchHistoryAround { channel: 1, message: 15 }]);
        let messages = [10, 20, 30].map(|id| crate::chat_message(id, "Moss", id, "hello", None)).to_vec();
        says(&mut rt, ServerMsg::HistoryAround { channel: 1, message: 15, messages, start: true, end: false });
        assert!(top(&rt, "msg-10") < top(&rt, "held-15") && top(&rt, "held-15") < top(&rt, "msg-20"));
        assert!(rt.find("chat/held-bar").is_none(), "you're there");
    }

    /// Only the messages near the screen are drawn, so this one isn't until it's gone to.
    #[test]
    fn one_scrolled_out_of_sight_has_a_way_there_too() {
        let (mut rt, mut sent) = window(PROTOCOL_VERSION, &[crate::MODERATOR]);
        // Spoilers, as the next rows Tab can reach are always drawn. The one held has its own id.
        let ids = (101..=400).filter(|&id| id != 120);
        let page = ids.map(|id| crate::chat_message(id, "Moss", id, "||hello||", None)).collect();
        rt.state.servers[0].messages.insert(1, page);
        says(&mut rt, ServerMsg::HeldMessages(vec![held(120, "kestrel", 1)]));
        // Rows are left out from the first view after they were drawn.
        rt.update(|_, _| {});
        crate::test_support::settle(&mut rt);
        assert!(rt.find("held-120").is_none());
        click(&mut rt, "chat/held-show");
        crate::test_support::settle(&mut rt);
        assert_eq!(sent(), [], "it's loaded");
        assert!(top(&rt, "msg-119") < top(&rt, "held-120") && top(&rt, "held-120") < top(&rt, "msg-121"));
        // Pressed where it is, as `click` scrolls back to before the jump.
        let (x, y) = rt.find("held-120/approve").unwrap();
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0);
        assert_eq!(sent(), [ClientMsg::ReviewHeld { message: 120, approve: true }]);
    }

    #[test]
    fn a_deleted_channel_takes_what_was_waiting_in_it() {
        let (mut rt, _) = window(PROTOCOL_VERSION, &[crate::MODERATOR]);
        says(&mut rt, ServerMsg::HeldMessages(vec![held(15, "kestrel", 1), held(16, "kestrel", 2)]));
        assert!(rt.find("channel-2/held").is_some());
        let mut channels = rt.state.servers[0].channels.clone();
        channels.retain(|c| c.id != 2);
        says(&mut rt, ServerMsg::ChannelsUpdated(channels));
        assert_eq!(rt.state.servers[0].automod.held.keys().copied().collect::<Vec<_>>(), [15]);
    }

    #[test]
    fn the_word_list_is_asked_for_and_changed() {
        let (mut rt, mut sent) = window(PROTOCOL_VERSION, &[crate::ADMIN]);
        rt.update(|s, _| s.open_server_settings(ServerTab::Automod));
        rt.frame(1.0);
        assert_eq!(sent(), [ClientMsg::FetchAutomodWords]);
        says(&mut rt, ServerMsg::AutomodWords(Vec::new()));
        assert!(rt.find("automod/empty").is_some());

        let add = |words: &[&str]| {
            let add = words.iter().map(|w| w.to_string()).collect();
            ClientMsg::Admin(AdminAction::ChangeAutomodWords { add, remove: Vec::new() })
        };
        typed(&mut rt, "Bad*, free  money,, bad*");
        assert_eq!(sent(), [add(&["bad*", "free money"])]);
        assert_eq!(rt.state.form_mut().automod_word.text, "");
        says(&mut rt, ServerMsg::AutomodWords(vec!["bad*".into(), "free money".into()]));
        assert!(rt.find("automod/word-bad*").is_some());

        typed(&mut rt, "BAD*");
        assert_eq!(sent(), [], "it's there already");
        typed(&mut rt, "fine, *");
        assert_eq!(sent(), []);
        assert!(rt.state.form_mut().notice.is_some());
        assert_eq!(rt.state.form_mut().automod_word.text, "fine, *", "to put right");

        click(&mut rt, "automod/remove-bad*");
        let remove = AdminAction::ChangeAutomodWords { add: Vec::new(), remove: vec!["bad*".into()] };
        assert_eq!(sent(), [ClientMsg::Admin(remove)]);
    }

    #[test]
    fn a_list_that_didnt_come_can_be_asked_for_again() {
        let (mut rt, mut sent) = window(PROTOCOL_VERSION, &[crate::ADMIN]);
        rt.update(|s, _| s.open_server_settings(ServerTab::Automod));
        rt.frame(1.0);
        sent();
        says(&mut rt, ServerMsg::Error { message: "slow down".into() });
        assert_eq!(sent(), []);
        click(&mut rt, "automod/retry");
        assert_eq!(sent(), [ClientMsg::FetchAutomodWords]);
    }

    #[test]
    fn older_servers_have_none_of_it() {
        let (mut rt, mut sent) = window(automod::SINCE - 1, &[crate::ADMIN]);
        assert!(!rt.state.servers[0].can_open_tab(ServerTab::Automod));
        rt.update(|s, _| s.fetch_held(0));
        assert_eq!(sent(), []);
        assert!(!rt.state.servers[0].moderates(1));
    }

    #[test]
    fn the_tab_takes_edit_server() {
        let (rt, _) = window(PROTOCOL_VERSION, &[crate::MODERATOR]);
        assert!(!rt.state.servers[0].can_open_tab(ServerTab::Automod));
        assert!(rt.state.servers[0].moderates(1));
    }
}
