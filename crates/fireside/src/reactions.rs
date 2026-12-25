//! Reactions in the app (see [`fireside_proto::reaction`]): adding and taking back yours, folding
//! in everyone else's, and who reacted. The chips are drawn in `ui/reactions.rs`; reactions are
//! picked with the composer's emoji picker, aimed at a message (see `ui/emoji_picker.rs`).
//!
//! Nothing changes on screen until the server says so: it tells everyone, you included.

use fireside_core::Command;
use fireside_proto::perms::PermissionInfo;
use fireside_proto::reaction::{self, Key, Reaction};
use fireside_proto::{ChannelId, ClientMsg, MessageId, Permissions};

use crate::profile::Lookup;
use crate::state::{Server, State, Status};
use crate::ui::emoji::Choice;

pub use reaction::SINCE;

/// How many people a reaction's tooltip names before "and N others".
const NAMED: usize = 5;

/// Key of the Add reaction button on a message's hover toolbar.
pub fn button_key(id: MessageId) -> String {
    format!("msg-{id}/react")
}

impl Server {
    /// May you put a new emoji on messages in `channel`? Taking yours back only needs a
    /// connection.
    pub fn can_react(&self, channel: ChannelId) -> bool {
        self.status == Status::Online && self.supports(SINCE) && self.can_in(channel, Permissions::ADD_REACTIONS)
    }

    /// May you add yours to a reaction a message in `channel` already has? An older server wants
    /// the same permission for that as for a new one.
    pub fn can_join_reactions(&self, channel: ChannelId) -> bool {
        let need =
            if self.supports(reaction::JOIN_SINCE) { Permissions::VIEW_CHANNELS } else { Permissions::ADD_REACTIONS };
        self.status == Status::Online && self.supports(SINCE) && self.can_in(channel, need)
    }

    /// How the server's settings describe `ADD_REACTIONS` when this server means more by it than
    /// this version does: one from before [`reaction::JOIN_SINCE`].
    pub fn older_reactions_permission(&self) -> Option<&'static PermissionInfo> {
        const OLDER: &PermissionInfo = &PermissionInfo {
            perm: Permissions::ADD_REACTIONS,
            key: "add_reactions",
            label: "Add reactions",
            description: "React to messages with emoji. This server is an older version, so without this people can't \
                          join reactions that are already there either.",
            parent: None,
            is_parent: false,
        };
        (!self.supports(reaction::JOIN_SINCE)).then_some(OLDER)
    }

    /// Whether you're one of the people who reacted with `r`.
    pub fn reacted(&self, r: &Reaction) -> bool {
        self.me().is_some_and(|me| r.by(&me.uid))
    }

    /// Folds in a [`fireside_proto::ServerMsg::Reacted`] for a loaded message.
    pub(crate) fn apply_reaction(
        &mut self,
        channel: ChannelId,
        message: MessageId,
        emoji: &str,
        uid: &str,
        added: bool,
    ) {
        let me = self.me().map(|u| u.uid.clone());
        let Some(m) = self.messages.get_mut(&channel).and_then(|l| l.iter_mut().find(|m| m.id == message)) else {
            return;
        };
        reaction::apply(&mut m.reactions, emoji, uid, added, me.as_deref());
    }
}

impl State {
    /// A reaction under a message was pressed: takes yours back, or adds yours to it.
    pub fn toggle_reaction(&mut self, channel: ChannelId, message: MessageId, emoji: &str) {
        let Some(server) = self.current() else { return };
        if server.status != Status::Online {
            return;
        }
        let Some(m) = server.message(channel, message) else { return };
        let Some(r) = m.reactions.iter().find(|r| reaction::same(&r.emoji, emoji)) else { return };
        let add = !server.reacted(r);
        if add && !server.can_join_reactions(channel) {
            return;
        }
        let msg = ClientMsg::React { channel, message, emoji: r.emoji.clone(), add };
        self.send(msg);
    }

    /// Reacts to a message with an emoji from the picker. Picking one you've already used
    /// leaves it as it is.
    pub fn react_with(&mut self, channel: ChannelId, message: MessageId, choice: &Choice) {
        let Some(server) = self.current() else { return };
        if !server.can_react(channel) {
            return;
        }
        let emoji = match choice {
            Choice::Unicode(e) => e.as_str().to_owned(),
            Choice::Custom(e) => fireside_proto::emoji::token(e),
        };
        let Some(m) = server.message(channel, message) else { return };
        if m.reactions.iter().any(|r| reaction::same(&r.emoji, &emoji) && server.reacted(r)) {
            return;
        }
        self.send(ClientMsg::React { channel, message, emoji, add: true });
    }

    /// What this server calls someone: from who's online, the members list, a loaded message of
    /// theirs, or an earlier lookup. `None` if none of those knows them yet.
    pub fn name_of(&self, server: &Server, uid: &str) -> Option<String> {
        if let Some(u) = server.user_by_uid(uid) {
            return Some(u.nickname.clone());
        }
        if let Some(m) = server.members.iter().flatten().find(|m| m.uid == uid) {
            return Some(m.nickname.clone());
        }
        // Their latest message, for the name they use now.
        let wrote = server.messages.values().flatten().filter(|m| m.author_uid == uid).max_by_key(|m| m.id);
        if let Some(m) = wrote {
            return Some(m.author_nickname.clone());
        }
        match self.known_users.get(&(server.bookmark.id, uid.to_owned())) {
            Some(Lookup::Found(known)) => Some(known.nickname.clone()),
            _ => None,
        }
    }

    /// The pointer is on a reaction: asks the server about anyone it names who can't be put a
    /// name to yet, so its tooltip can name them.
    pub fn look_up_reactors(&mut self, channel: ChannelId, message: MessageId, emoji: &str) {
        let Some(server) = self.current() else { return };
        if server.status != Status::Online {
            return;
        }
        let Some(m) = server.message(channel, message) else { return };
        let Some(r) = m.reactions.iter().find(|r| reaction::same(&r.emoji, emoji)) else { return };
        let id = server.bookmark.id;
        let unknown: Vec<String> = r
            .uids
            .iter()
            .filter(|uid| self.name_of(server, uid).is_none() && !self.known_users.contains_key(&(id, (*uid).clone())))
            .cloned()
            .collect();
        for uid in unknown {
            self.known_users.insert((id, uid.clone()), Lookup::Pending);
            self.command(Command::Send { server: id, msg: ClientMsg::FetchUser { uid } });
        }
    }

    /// A reaction's tooltip: who reacted, you first, then by name as far as [`NAMED`], and the
    /// emoji's shortcode. Someone not known by name yet counts among the others.
    pub fn reactors(&self, server: &Server, r: &Reaction) -> String {
        let me = &self.me.uid;
        let mine = r.by(me);
        let mut names: Vec<String> = Vec::new();
        if mine {
            names.push("You".into());
        }
        let others = r.uids.iter().filter(|uid| *uid != me);
        names.extend(others.filter_map(|uid| self.name_of(server, uid)).take(NAMED - names.len()));
        let rest = (r.count as usize).saturating_sub(names.len());
        let who = match (names.as_slice(), rest) {
            ([], 1) => "1 person".to_owned(),
            ([], n) => format!("{n} people"),
            ([one], 0) => one.clone(),
            (named, 0) => format!("{} and {}", named[..named.len() - 1].join(", "), named[named.len() - 1]),
            (named, n) => {
                let others = if n == 1 { "1 other".to_owned() } else { format!("{n} others") };
                format!("{} and {others}", named.join(", "))
            }
        };
        format!("{who} reacted with {}", self.reaction_name(server, &r.emoji))
    }

    /// A reaction's emoji as a shortcode: `:thumbsup:`, or `:name:` for the server's own.
    pub fn reaction_name(&self, server: &Server, emoji: &str) -> String {
        match reaction::key(emoji) {
            Key::Server(id) => {
                let list = crate::ui::custom_emoji::of(self, server.bookmark.id);
                let name = crate::ui::custom_emoji::by_id(list, id).map(|e| e.name.as_str());
                let sent = fireside_proto::emoji::token_at(emoji).map(|(_, name, _)| name);
                format!(":{}:", name.or(sent).unwrap_or("emoji"))
            }
            Key::Standard(text) => match emojis::get(text) {
                Some(e) => e.shortcode().map_or_else(|| e.name().to_owned(), |c| format!(":{c}:")),
                None => text.to_owned(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use fireside_core::ServerEvent;
    use fireside_proto::{ServerMsg, TextMessage};

    use super::*;

    fn message(id: MessageId, reactions: Vec<Reaction>) -> TextMessage {
        TextMessage {
            id,
            channel: 1,
            author_uid: "author".into(),
            author_nickname: "Author".into(),
            body: "hi".into(),
            sent_at: 0,
            pings: Vec::new(),
            mass: None,
            role_pings: Vec::new(),
            reply: None,
            edited_at: None,
            pinned: None,
            reactions,
            attachments: Vec::new(),
        }
    }

    fn reacted(emoji: &str, uid: &str, added: bool) -> fireside_core::Event {
        let msg = ServerMsg::Reacted { channel: 1, message: 1, emoji: emoji.into(), uid: uid.into(), added };
        fireside_core::Event::Server { server: 1, event: ServerEvent::Message(msg) }
    }

    /// Changes fold in, edits keep them, and pressing one says the right thing.
    #[test]
    fn reactions_follow_the_server() {
        let mut s = crate::offline_state();
        crate::reactions_chat(&mut s);
        let me = s.current().unwrap().me().unwrap().uid.clone();
        let first = |s: &State| s.current().unwrap().message(1, 1).unwrap().reactions.clone();
        let before = first(&s).len();

        s.apply(reacted("🦊", "someone", true));
        s.apply(reacted("🦊", &me, true));
        let fox = first(&s).into_iter().find(|r| r.emoji == "🦊").unwrap();
        assert_eq!((fox.count, s.current().unwrap().reacted(&fox)), (2, true));
        assert_eq!(first(&s).len(), before + 1);

        // An edit leaves them as they are.
        let mut edited = message(1, Vec::new());
        edited.body = "changed".into();
        edited.edited_at = Some(5);
        s.apply(fireside_core::Event::Server {
            server: 1,
            event: ServerEvent::Message(ServerMsg::MessageEdited(edited)),
        });
        assert_eq!(first(&s).len(), before + 1);
        assert_eq!(s.current().unwrap().message(1, 1).unwrap().body, "changed");
        // So does pinning it.
        let mut pinned = message(1, Vec::new());
        pinned.pinned = Some(fireside_proto::Pin { by_uid: me.clone(), by_nickname: "ember".into(), at: 9 });
        s.apply(fireside_core::Event::Server { server: 1, event: ServerEvent::Message(ServerMsg::PinChanged(pinned)) });
        assert_eq!(first(&s).len(), before + 1);
        assert!(s.current().unwrap().message(1, 1).unwrap().pinned.is_some());

        s.apply(reacted("🦊", &me, false));
        s.apply(reacted("🦊", "someone", false));
        assert_eq!(first(&s).len(), before, "the last one out takes it away");
    }

    /// Names asked for on a connection that's gone are asked for again on the next.
    #[test]
    fn a_name_lost_with_the_connection_is_asked_for_again() {
        let mut s = crate::offline_state();
        crate::reactions_chat(&mut s);
        let back = crate::reads::tests::signed_in(&s, fireside_proto::PROTOCOL_VERSION);
        let (core, mut rx) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        let mut asked = |s: &mut State| {
            let thumb = Reaction { emoji: "👍".into(), count: 1, uids: vec!["stranger".into()] };
            s.servers[0].messages.insert(1, vec![message(1, vec![thumb])]);
            s.look_up_reactors(1, 1, "👍");
            std::iter::from_fn(|| rx.try_recv().ok())
                .filter(|c| matches!(c, Command::Send { msg: ClientMsg::FetchUser { uid }, .. } if uid == "stranger"))
                .count()
        };
        assert_eq!((asked(&mut s), asked(&mut s)), (1, 0), "once per connection");
        let lost = ServerEvent::Disconnected { reason: "lost".into() };
        s.apply(fireside_core::Event::Server { server: 1, event: lost });
        s.connect(0);
        s.apply(fireside_core::Event::Server { server: 1, event: back });
        assert_eq!(asked(&mut s), 1);
    }

    #[test]
    fn tooltips_name_who_reacted() {
        let mut s = crate::offline_state();
        crate::reactions_chat(&mut s);
        let server = s.current().unwrap();
        let me = server.me().unwrap().uid.clone();
        let ash = server.users.iter().find(|u| u.uid != me).unwrap().uid.clone();
        let r = |count, uids: &[&str]| Reaction {
            emoji: "👍".into(),
            count,
            uids: uids.iter().map(|u| u.to_string()).collect(),
        };
        let name = |uid: &str| s.name_of(server, uid).unwrap();
        assert_eq!(s.reactors(server, &r(1, &[&me])), "You reacted with :+1:");
        assert_eq!(s.reactors(server, &r(2, &[&ash, &me])), format!("You and {} reacted with :+1:", name(&ash)));
        assert_eq!(s.reactors(server, &r(4, &[&ash])), format!("{} and 3 others reacted with :+1:", name(&ash)));
        assert_eq!(s.reactors(server, &r(2, &["stranger", "nobody"])), "2 people reacted with :+1:");
        s.servers[0].session = None;
        assert_eq!(s.reactors(&s.servers[0], &r(1, &[&me])), "You reacted with :+1:", "offline too");
    }
}
