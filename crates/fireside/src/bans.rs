//! Timing out, kicking, banning, and lifting timeouts and bans: the dialog every menu opens first,
//! the ban list in server settings, and being the one removed. The server decides for real (see
//! [`fireside_proto::bans`] and [`fireside_proto::timeouts`]); the checks here pick what's offered.
//! Drawing lives in `ui/bans.rs`.

use fireside_proto::bans::{self, Ban, MAX_REASON_CHARS};
use fireside_proto::perms::Hierarchy;
use fireside_proto::{AdminAction, ClientMsg, ImageHash, Member, Permissions, RoleId, ServerMsg, timeouts};
use rune::{PopupItem, TextEdit, Tx};

use crate::state::{Page, Server, ServerForm, ServerTab, State, Status};

/// Key of the dialog's reason field.
pub const REASON: &str = "moderation/reason";
/// Bans drawn at first, and added by "Show more".
pub const BANS_SHOWN: usize = 50;

/// What the dialog asks about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Kick,
    Ban,
    Unban,
    /// Also to change the one they're in.
    TimeOut,
    LiftTimeout,
}

impl Action {
    /// What it goes by in menus and keys.
    pub fn verb(self) -> &'static str {
        match self {
            Self::Kick => "kick",
            Self::Ban => "ban",
            Self::Unban => "unban",
            Self::TimeOut => "time-out",
            Self::LiftTimeout => "lift-timeout",
        }
    }

    /// The action a menu's `pick` stands for, if it's one of [`Server::moderation_items`].
    pub fn picked(pick: &str) -> Option<Self> {
        Self::OFFERED.into_iter().find(|a| a.verb() == pick)
    }

    /// What menus and cards offer, in this order.
    pub const OFFERED: [Self; 4] = [Self::TimeOut, Self::LiftTimeout, Self::Kick, Self::Ban];

    /// Whether the dialog asks for a reason.
    pub fn takes_reason(self) -> bool {
        matches!(self, Self::Kick | Self::Ban | Self::TimeOut)
    }

    fn permission(self) -> Permissions {
        match self {
            Self::Kick => Permissions::KICK_MEMBERS,
            Self::Ban | Self::Unban => Permissions::BAN_MEMBERS,
            Self::TimeOut | Self::LiftTimeout => Permissions::TIMEOUT_MEMBERS,
        }
    }
}

/// The open "Time them out, kick, ban or unban them?" dialog. It names an identity, not a session, so it stays
/// about the same person whatever device they're on.
pub struct Moderation {
    /// Bookmark id of the server it's on.
    pub server: u64,
    pub uid: String,
    pub nickname: String,
    pub avatar: Option<ImageHash>,
    pub what: Action,
}

/// You were kicked or banned, until you connect again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Removed {
    pub banned: bool,
    /// `None` if none was given.
    pub reason: Option<String>,
}

impl Removed {
    pub fn new(banned: bool, reason: &str) -> Self {
        Self { banned, reason: bans::given(&bans::clean_reason(reason)).map(str::to_owned) }
    }

    pub fn how(&self) -> &'static str {
        if self.banned { "banned" } else { "kicked" }
    }
}

/// A server's bans, once the Bans tab has asked for them. The server keeps them current from then
/// on, for as long as you may ban.
#[derive(Default)]
pub struct BanList {
    pub list: Vec<Ban>,
    /// The first page is here.
    pub loaded: bool,
    /// More is on its way.
    pub loading: bool,
    /// The server refused to send it, or the rest of it. Stays until it's asked for again, so what
    /// did come isn't taken for all of it.
    pub failed: bool,
}

impl BanList {
    fn put(&mut self, ban: Ban) {
        self.list.retain(|b| b.uid != ban.uid);
        self.list.push(ban);
    }

    /// Follows the server's messages about bans. Returns where the next page starts, if there's one.
    pub fn saw(&mut self, msg: &ServerMsg) -> Option<String> {
        match msg {
            ServerMsg::Bans { after, bans, next } => {
                if after.is_none() {
                    self.list.clear();
                }
                bans.iter().for_each(|b| self.put(b.clone()));
                (self.loaded, self.loading, self.failed) = (true, next.is_some(), false);
                return next.clone();
            }
            // Until it's asked for, the first page will have them.
            ServerMsg::BanAdded(ban) if self.loaded => self.put(ban.clone()),
            ServerMsg::BanLifted { uid } => self.list.retain(|b| b.uid != *uid),
            ServerMsg::Error { .. } if self.loading => (self.loading, self.failed) = (false, true),
            _ => {}
        }
        None
    }

    /// Those matching `query` by name, UID, reason or who made them, newest first. Older servers
    /// didn't record when, so those come last.
    pub fn matching(&self, query: &str) -> Vec<&Ban> {
        let query = query.trim().to_lowercase();
        let has = |text: &str| text.to_lowercase().contains(&query);
        let mut found: Vec<&Ban> = self
            .list
            .iter()
            .filter(|b| {
                has(&b.nickname)
                    || has(&b.uid)
                    || has(&b.reason)
                    || b.by.as_ref().is_some_and(|by| has(&by.nickname) || has(&by.uid))
            })
            .collect();
        found.sort_by_cached_key(|b| (std::cmp::Reverse(b.at), b.nickname.to_lowercase(), b.uid.clone()));
        found
    }
}

impl Server {
    /// Someone who has been here and isn't banned, connected or not.
    fn member(&self, uid: &str) -> Option<&Member> {
        self.members.iter().flatten().find(|m| m.uid == uid)
    }

    fn ban(&self, uid: &str) -> Option<&Ban> {
        self.bans.list.iter().find(|b| b.uid == uid)
    }

    /// Why you can't do `what` to `uid` right now, or `None` if you can.
    pub fn cant_moderate(&self, what: Action, uid: &str) -> Option<&'static str> {
        if self.status != Status::Online {
            return Some("You're not connected to this server right now.");
        }
        if self.is_my_uid(uid) {
            return Some("That's you.");
        }
        if self.timed_out() {
            return Some("You're timed out, so you can't do this right now.");
        }
        let timeout = matches!(what, Action::TimeOut | Action::LiftTimeout);
        if timeout && !self.supports(timeouts::SINCE) {
            return Some("This server is too old for timeouts.");
        }
        if !self.can(what.permission()) {
            return Some(match what {
                Action::Kick => "You don't have the Kick members permission any more.",
                Action::Ban | Action::Unban => "You don't have the Ban members permission any more.",
                Action::TimeOut | Action::LiftTimeout => "You don't have the Time out members permission any more.",
            });
        }
        let online = self.person(uid);
        let roles: &[RoleId] = match what {
            Action::Unban => match self.ban(uid) {
                Some(ban) => &ban.roles,
                None => return Some("They aren't banned any more."),
            },
            Action::LiftTimeout if self.timeout_of(uid).is_none() => return Some("They aren't timed out any more."),
            _ if self.is_owner(uid) => {
                return Some("They own this server, so nobody can time them out, kick or ban them.");
            }
            Action::Kick => match online {
                Some(u) => &u.roles,
                None => return Some("They've already left."),
            },
            Action::Ban | Action::TimeOut | Action::LiftTimeout => match (online, self.member(uid)) {
                (Some(u), _) => &u.roles,
                (None, _) if what == Action::Ban && !self.supports(bans::SINCE) => {
                    return Some("They've left, and this server is too old to ban people who aren't connected.");
                }
                (None, Some(m)) => &m.roles,
                (None, None) => return Some("They aren't a member here any more."),
            },
        };
        let outranked = self.hierarchy().outranks_member(&Hierarchy::of(&self.roles, roles));
        (!outranked).then_some("They're ranked level with or above you.")
    }

    /// The time out, kick and ban entries of someone's menu, those you may use.
    pub fn moderation_items(&self, uid: &str, nickname: &str) -> Vec<PopupItem> {
        let label = |what| match what {
            Action::TimeOut if self.timeout_of(uid).is_some() => format!("Change {nickname}'s timeout…"),
            Action::TimeOut => format!("Time out {nickname}…"),
            Action::LiftTimeout => format!("End {nickname}'s timeout…"),
            Action::Kick => format!("Kick {nickname}…"),
            Action::Ban | Action::Unban => format!("Ban {nickname}…"),
        };
        Action::OFFERED
            .into_iter()
            .filter(|what| self.cant_moderate(*what, uid).is_none())
            .map(|what| PopupItem::new(what.verb(), label(what)).destructive(what.takes_reason()))
            .collect()
    }
}

impl State {
    /// A menu's pick, if it's one of [`Server::moderation_items`].
    pub fn moderation_pick(&mut self, pick: &str, uid: &str, tx: &mut Tx) {
        if let Some(what) = Action::picked(pick) {
            self.ask_moderation(what, uid, tx);
        }
    }

    /// Opens the dialog, ready to type a reason.
    pub fn ask_moderation(&mut self, what: Action, uid: &str, tx: &mut Tx) {
        self.open_moderation(what, uid);
        if self.moderation.is_some() && what.takes_reason() {
            tx.focus_when_shown(REASON, false);
        }
    }

    /// Opens the dialog about `uid` on the selected server, if you may do `what` to them.
    pub fn open_moderation(&mut self, what: Action, uid: &str) {
        let Some(server) = self.current().filter(|s| s.cant_moderate(what, uid).is_none()) else { return };
        let (nickname, avatar) = if what == Action::Unban {
            server.ban(uid).map(|b| (b.nickname.clone(), b.avatar))
        } else {
            let online = server.person(uid).map(|u| (u.nickname.clone(), u.avatar));
            online.or_else(|| server.member(uid).map(|m| (m.nickname.clone(), m.avatar)))
        }
        .unwrap_or_default();
        self.moderation = Some(Moderation { server: server.bookmark.id, uid: uid.to_owned(), nickname, avatar, what });
        self.moderation_reason = TextEdit::new("");
        self.moderation_length = Default::default();
        self.profile_card = None;
    }

    /// The dialog and the server it's about, while that's the one on screen.
    pub fn open_moderation_dialog(&self) -> Option<(&Moderation, &Server)> {
        let dialog = self.moderation.as_ref()?;
        self.current().filter(|s| s.bookmark.id == dialog.server).map(|s| (dialog, s))
    }

    /// How much longer than allowed the dialog's reason is, in characters.
    pub fn reason_too_long(&self) -> usize {
        self.moderation_reason.text.trim().chars().count().saturating_sub(MAX_REASON_CHARS)
    }

    /// The dialog's button. Does nothing while it couldn't work: the dialog says why.
    pub fn confirm_moderation(&mut self) {
        let Some((dialog, server)) = self.open_moderation_dialog() else { return };
        if self.reason_too_long() > 0 || server.cant_moderate(dialog.what, &dialog.uid).is_some() {
            return;
        }
        let length = self.moderation_length.secs();
        let (uid, reason) = (dialog.uid.clone(), bans::clean_reason(&self.moderation_reason.text));
        // Whichever device they're on now. It's the person who's removed, from all of them.
        let session = server.person(&uid).map(|u| u.session);
        let action = match (dialog.what, session) {
            (Action::Unban, _) => AdminAction::Unban { uid },
            (Action::LiftTimeout, _) => AdminAction::LiftTimeout { uid },
            (Action::TimeOut, _) => match length {
                Ok(secs) => AdminAction::TimeOut { uid, secs, reason },
                Err(_) => return,
            },
            (Action::Ban, _) if server.supports(bans::SINCE) => AdminAction::BanMember { uid, reason },
            (Action::Ban, Some(session)) => AdminAction::Ban { session, reason },
            (Action::Kick, Some(session)) => AdminAction::Kick { session, reason },
            (Action::Ban | Action::Kick, None) => return,
        };
        self.moderation = None;
        self.admin(action);
    }

    /// Asks for the ban list if the Bans tab is waiting for it, and forgets one you may not see.
    /// Called whenever either could have changed.
    pub fn sync_bans(&mut self, index: usize) {
        let on_tab = self.selected == Some(index) && self.page == Page::ServerSettings(ServerTab::Bans);
        let server = &mut self.servers[index];
        if !server.can_open_tab(ServerTab::Bans) {
            server.bans = BanList::default();
        } else if on_tab && !server.bans.loaded && !server.bans.loading && !server.bans.failed {
            self.fetch_bans(index, None);
        }
    }

    /// Asks for the bans after the UID `after`. Connecting starts the list afresh, so there's no
    /// asking before then.
    pub fn fetch_bans(&mut self, index: usize, after: Option<String>) {
        let server = &mut self.servers[index];
        if server.status != Status::Online {
            return;
        }
        (server.bans.loading, server.bans.failed) = (true, false);
        let server = server.bookmark.id;
        self.command(fireside_core::Command::Send { server, msg: ClientMsg::FetchBans { after } });
    }

    /// After a kick or ban (`live`), or being turned away as banned. Nothing reconnects by itself
    /// from here (see [`crate::reconnect`]).
    pub fn was_removed(&mut self, index: usize, removed: Removed, live: bool) {
        let server = &mut self.servers[index];
        let id = server.bookmark.id;
        server.status = Status::Failed(format!("You were {} from this server.", removed.how()));
        server.retry.give_up();
        if live {
            // Everything open on it is over.
            self.moderation.take_if(|m| m.server == id);
            self.profile_card.take_if(|c| c.server == id);
            self.channel_dialog.open.take_if(|(server, _)| *server == id);
            let looking = self.selected == Some(index);
            if looking && matches!(self.page, Page::ServerSettings(_)) {
                self.page = Page::Server;
            }
            // The server's page says it. Anywhere else, this does.
            if !(looking && self.page == Page::Server) {
                let why = removed.reason.as_ref().map_or(String::new(), |r| format!(" Reason: {r}"));
                let name = &self.servers[index].bookmark.name;
                self.error = Some(format!("You were {} from {name}.{why}", removed.how()));
            }
        }
        self.servers[index].removed = Some(removed);
    }
}

impl ServerForm {
    /// Draws more of the ban list.
    pub fn show_more_bans(&mut self) {
        self.bans_shown += BANS_SHOWN;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use fireside_core::{Command, Event, ServerEvent};
    use fireside_proto::bans::BannedBy;
    use fireside_proto::{PROTOCOL_VERSION, RejectReason, Role};
    use rune::{Env, Runtime};

    use super::*;
    use crate::test_support::{click, right_click};

    pub(crate) const JUNIPER: &str = "Juniper-uid-0000000000000000000";
    pub(crate) const ROOK: &str = "Rook-uid-0000000000000000000";
    const HAZEL: &str = "Hazel-uid-0000000000000000000";
    const ME: &str = "ember-uid-0000000000000000000";

    /// The demo server with everyone who's been there, you an administrator, and what's sent.
    pub(crate) fn window(version: u32) -> (Runtime<State>, impl FnMut() -> Vec<Command>) {
        let mut s = crate::offline_state();
        crate::members_offline(&mut s);
        s.servers[0].protocol = version;
        let (core, mut commands) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 3000.0), Env::new(true, 1.0));
        rt.frame(0.0);
        (rt, move || std::iter::from_fn(|| commands.try_recv().ok()).collect())
    }

    fn event(rt: &mut Runtime<State>, event: ServerEvent) {
        rt.update(|s, _| s.apply(Event::Server { server: 1, event }));
        rt.frame(1.0);
    }

    fn says(rt: &mut Runtime<State>, msg: ServerMsg) {
        event(rt, ServerEvent::Message(msg));
    }

    pub(crate) fn pick(rt: &mut Runtime<State>, item: &str) {
        rt.resolve_popup(Some(item)).unwrap();
        rt.frame(1.0);
    }

    /// Which of kick and ban the open menu offers. Closes it.
    fn offered(rt: &mut Runtime<State>) -> (bool, bool) {
        let menu = rt.popup_menu().expect("a menu opens");
        let has = (menu.find("kick").is_some(), menu.find("ban").is_some());
        rt.resolve_popup(None).unwrap();
        has
    }

    pub(crate) fn sent(commands: Vec<Command>) -> Vec<ClientMsg> {
        let sent = |c| if let Command::Send { msg, .. } = c { Some(msg) } else { None };
        commands.into_iter().filter_map(sent).collect()
    }

    /// Admin actions and ban list requests among what's sent.
    fn ours(commands: Vec<Command>) -> Vec<ClientMsg> {
        let ours = |m: &ClientMsg| matches!(m, ClientMsg::Admin(_) | ClientMsg::FetchBans { .. });
        sent(commands).into_iter().filter(ours).collect()
    }

    fn ban(uid: &str, at: Option<i64>, reason: &str) -> Ban {
        Ban {
            uid: uid.into(),
            nickname: uid.into(),
            avatar: None,
            roles: Vec::new(),
            reason: reason.into(),
            at,
            by: at.map(|_| BannedBy { uid: ME.into(), nickname: "ember".into() }),
        }
    }

    fn page(rt: &mut Runtime<State>, after: Option<&str>, bans: Vec<Ban>, next: Option<&str>) {
        says(rt, ServerMsg::Bans { after: after.map(Into::into), bans, next: next.map(Into::into) });
    }

    /// The demo's roles, with your administrator one changed.
    pub(crate) fn roles(rt: &mut Runtime<State>, change: impl FnOnce(&mut Role)) {
        let mut roles = rt.state.servers[0].roles.clone();
        change(roles.iter_mut().find(|r| r.name == "Admin").unwrap());
        says(rt, ServerMsg::RolesUpdated(roles));
    }

    /// Every way in opens the same dialog, and nothing happens before its button is pressed.
    #[test]
    fn every_menu_asks_first_and_takes_a_reason() {
        let (mut rt, mut commands) = window(PROTOCOL_VERSION);
        type Open = fn(&mut Runtime<State>);
        let ways: [Open; 3] = [
            |rt| {
                right_click(rt, "member-2");
                pick(rt, "kick");
            },
            |rt| {
                click(rt, "member-2");
                click(rt, "profile-card/kick");
            },
            |rt| {
                rt.update(|s, _| s.open_server_settings(ServerTab::Members));
                rt.frame(1.0);
                click(rt, &format!("members/{JUNIPER}/more"));
                pick(rt, "kick");
            },
        ];
        for open in ways {
            open(&mut rt);
            assert!(rt.find("moderation").is_some() && rt.find("profile-card").is_none());
            assert!(ours(commands()).is_empty(), "nothing before confirming");
            click(&mut rt, "moderation/cancel");
            assert!(rt.find("moderation").is_none() && ours(commands()).is_empty());

            open(&mut rt);
            assert_eq!(rt.state.moderation_reason.text, "", "nothing left over");
            rt.state.moderation_reason = TextEdit::new(" calm\ndown ");
            click(&mut rt, "moderation/confirm");
            let kick = AdminAction::Kick { session: 2, reason: "calm down".into() };
            assert_eq!(ours(commands()), [ClientMsg::Admin(kick)]);
            assert!(rt.find("moderation").is_none());
            rt.state.page = Page::Server;
            rt.frame(1.0);
        }
    }

    /// Webhooks and apps aren't people: nothing on their messages leads to a kick or ban.
    #[test]
    fn webhooks_and_apps_are_never_offered_for_it() {
        let (mut rt, mut commands) = window(PROTOCOL_VERSION);
        rt.update(|s, _| crate::webhook_chat(s));
        rt.frame(1.0);
        ours(commands());
        for (message, uid) in [(2, "webhook.1"), (5, "app.1")] {
            let author = rt.state.servers[0].messages[&1].iter().find(|m| m.id == message).unwrap();
            assert_eq!(author.author_uid, uid);
            assert!(rt.find(&format!("msg-{message}/author")).is_none(), "no profile card");
            right_click(&mut rt, &format!("msg-{message}"));
            assert_eq!(offered(&mut rt), (false, false));
            for what in [Action::Kick, Action::Ban, Action::Unban] {
                rt.update(|s, _| s.open_moderation(what, uid));
                assert!(rt.state.moderation.is_none(), "{what:?} {uid}");
            }
        }
        // A person's message still leads to their card.
        assert!(rt.find("msg-1/author").is_some() && ours(commands()).is_empty());
    }

    #[test]
    fn people_who_arent_connected_can_be_banned_by_identity() {
        let (mut rt, mut commands) = window(PROTOCOL_VERSION);
        let row = format!("member-offline-{ROOK}");
        right_click(&mut rt, &row);
        assert_eq!(offered(&mut rt), (false, true), "nobody to kick");
        click(&mut rt, &row);
        assert!(rt.find("profile-card/kick").is_none());
        click(&mut rt, "profile-card/ban");
        click(&mut rt, "moderation/confirm");
        let ban = AdminAction::BanMember { uid: ROOK.into(), reason: String::new() };
        assert_eq!(ours(commands()), [ClientMsg::Admin(ban)]);
    }

    /// Older servers only ban a session, and have no list.
    #[test]
    fn older_servers_are_offered_only_what_they_can_do() {
        let (mut rt, mut commands) = window(bans::SINCE - 1);
        right_click(&mut rt, &format!("member-offline-{ROOK}"));
        assert_eq!(offered(&mut rt), (false, false));
        right_click(&mut rt, "member-2");
        pick(&mut rt, "ban");
        // They leave, and there's no naming them there any more.
        rt.state.moderation_reason = TextEdit::new("spam");
        let juniper = rt.state.servers[0].users.iter().find(|u| u.session == 2).unwrap().clone();
        says(&mut rt, ServerMsg::UserLeft { session: 2 });
        click(&mut rt, "moderation/confirm");
        assert!(rt.find("moderation/refused").is_some() && ours(commands()).is_empty());
        // Back, on another session.
        says(&mut rt, ServerMsg::UserJoined(fireside_proto::UserInfo { session: 90, ..juniper }));
        click(&mut rt, "moderation/confirm");
        assert_eq!(ours(commands()), [ClientMsg::Admin(AdminAction::Ban { session: 90, reason: "spam".into() })]);

        rt.update(|s, _| s.open_server_settings(ServerTab::Members));
        rt.frame(1.0);
        assert!(rt.find("server-settings/tab-Members").is_some() && rt.find("server-settings/tab-Bans").is_none());
        assert!(ours(commands()).is_empty());
    }

    #[test]
    fn nothing_is_offered_on_yourself_the_owner_or_people_level_with_you() {
        let (mut rt, _commands) = window(PROTOCOL_VERSION);
        right_click(&mut rt, "member-1");
        assert_eq!(offered(&mut rt), (false, false), "yourself");
        // An administrator, like you.
        right_click(&mut rt, &format!("member-offline-{HAZEL}"));
        assert_eq!(offered(&mut rt), (false, false), "level with you");
        right_click(&mut rt, "member-2");
        assert_eq!(offered(&mut rt), (true, true));
        says(&mut rt, ServerMsg::ServerOwner { uid: Some(JUNIPER.into()) });
        right_click(&mut rt, "member-2");
        assert_eq!(offered(&mut rt), (false, false), "the owner");
        click(&mut rt, "member-2");
        assert!(rt.find("profile-card").is_some());
        assert!(rt.find("profile-card/kick").is_none() && rt.find("profile-card/ban").is_none());
        rt.update(|s, _| s.open_moderation(Action::Ban, JUNIPER));
        assert!(rt.state.moderation.is_none());
    }

    /// What you may do can change while you're typing: the dialog says so, keeps what you typed,
    /// and sends nothing.
    #[test]
    fn changes_while_the_dialog_is_open_count() {
        let (mut rt, mut commands) = window(PROTOCOL_VERSION);
        rt.update(|s, _| s.open_moderation(Action::Ban, JUNIPER));
        rt.state.moderation_reason = TextEdit::new("spam");
        let mut refused = |rt: &mut Runtime<State>, what: &str| {
            click(rt, "moderation/confirm");
            assert!(rt.find("moderation/refused").is_some(), "{what}");
            assert!(ours(commands()).is_empty(), "{what}");
            assert_eq!(rt.state.moderation_reason.text, "spam", "{what}");
        };
        says(&mut rt, ServerMsg::ServerOwner { uid: Some(JUNIPER.into()) });
        refused(&mut rt, "they took ownership");
        says(&mut rt, ServerMsg::ServerOwner { uid: None });
        roles(&mut rt, |admin| admin.permissions = Permissions::KICK_MEMBERS);
        refused(&mut rt, "you lost the permission");
        roles(&mut rt, |admin| (admin.permissions, admin.position) = (Permissions::ADMINISTRATOR, 1));
        refused(&mut rt, "they rank above you");
        roles(&mut rt, |admin| admin.position = 3);
        // Leaving doesn't get anyone out of a ban.
        says(&mut rt, ServerMsg::UserLeft { session: 2 });
        rt.state.moderation_reason = TextEdit::new("x".repeat(MAX_REASON_CHARS + 1));
        rt.frame(1.0);
        click(&mut rt, "moderation/confirm");
        assert!(rt.find("moderation/too-long").is_some() && rt.state.moderation.is_some());
        rt.state.moderation_reason = TextEdit::new("spam");
        rt.frame(1.0);
        assert!(rt.find("moderation/refused").is_none());
        click(&mut rt, "moderation/confirm");
        assert!(rt.state.moderation.is_none());
    }

    #[test]
    fn the_ban_list_loads_in_pages_and_stays_current() {
        let (mut rt, mut commands) = window(PROTOCOL_VERSION);
        says(&mut rt, ServerMsg::BanAdded(ban("early", Some(1), "")));
        assert!(ours(commands()).is_empty(), "not asked for until it's looked at");
        rt.update(|s, _| s.open_server_settings(ServerTab::Bans));
        rt.frame(1.0);
        assert_eq!(ours(commands()), [ClientMsg::FetchBans { after: None }]);
        page(&mut rt, None, vec![ban("a", Some(10), "spam"), ban("b", None, "")], Some("b"));
        assert_eq!(ours(commands()), [ClientMsg::FetchBans { after: Some("b".into()) }]);
        // Lifted and made while the rest is on its way.
        says(&mut rt, ServerMsg::BanLifted { uid: "a".into() });
        says(&mut rt, ServerMsg::BanAdded(ban("d", Some(30), "links")));
        page(&mut rt, Some("b"), vec![ban("c", Some(20), ""), ban("d", Some(30), "links")], None);
        let uids = |rt: &Runtime<State>, query: &str| -> Vec<String> {
            rt.state.servers[0].bans.matching(query).into_iter().map(|b| b.uid.clone()).collect()
        };
        assert_eq!(uids(&rt, ""), ["d", "c", "b"], "newest first, undated last");
        assert_eq!(uids(&rt, " LINK "), ["d"]);
        assert_eq!(uids(&rt, "ember"), ["d", "c"], "by who made it");
        assert!(ours(commands()).is_empty());

        click(&mut rt, "bans/c/unban");
        click(&mut rt, "moderation/confirm");
        assert_eq!(ours(commands()), [ClientMsg::Admin(AdminAction::Unban { uid: "c".into() })]);
        says(&mut rt, ServerMsg::BanLifted { uid: "c".into() });
        assert!(rt.find("bans/c").is_none() && rt.find("bans/b").is_some());

        // Without the permission it goes, and comes back afresh with it.
        roles(&mut rt, |admin| admin.permissions = Permissions::KICK_MEMBERS);
        assert!(rt.find("bans/b").is_none() && rt.state.servers[0].bans.list.is_empty());
        roles(&mut rt, |admin| admin.permissions = Permissions::ADMINISTRATOR);
        assert_eq!(ours(commands()), [ClientMsg::FetchBans { after: None }]);
        says(&mut rt, ServerMsg::Error { message: "slow down".into() });
        assert!(ours(commands()).is_empty(), "no asking over and over");
        click(&mut rt, "bans/retry");
        assert_eq!(ours(commands()), [ClientMsg::FetchBans { after: None }]);
    }

    #[test]
    fn a_list_missing_a_page_says_so() {
        let (mut rt, mut commands) = window(PROTOCOL_VERSION);
        rt.update(|s, _| s.open_server_settings(ServerTab::Bans));
        page(&mut rt, None, vec![ban("a", Some(10), "")], Some("a"));
        assert!(rt.find("bans/retry").is_none());
        says(&mut rt, ServerMsg::Error { message: "slow down".into() });
        assert!(rt.find("bans/a").is_some());
        commands();
        click(&mut rt, "bans/retry");
        assert_eq!(ours(commands()), [ClientMsg::FetchBans { after: None }]);
        page(&mut rt, None, vec![ban("a", Some(10), ""), ban("b", Some(20), "")], None);
        assert!(rt.find("bans/b").is_some() && rt.find("bans/retry").is_none());
    }

    /// Not even after looking at something else: it's asked for again when you come back.
    #[test]
    fn a_list_missing_a_page_is_never_taken_for_all_of_it() {
        let again = [ClientMsg::FetchBans { after: None }];
        let (mut rt, mut commands) = window(PROTOCOL_VERSION);
        let open = |rt: &mut Runtime<State>, tab| {
            rt.update(|s, _| s.open_server_settings(tab));
            rt.frame(1.0);
        };
        let whole = |rt: &Runtime<State>| {
            let bans = &rt.state.servers[0].bans;
            bans.loaded && !bans.loading && !bans.failed
        };
        open(&mut rt, ServerTab::Bans);
        commands();
        for close in [false, true] {
            page(&mut rt, None, vec![ban("a", Some(10), "")], Some("a"));
            says(&mut rt, ServerMsg::Error { message: "slow down".into() });
            commands();
            if close {
                rt.update(|s, _| s.close_settings());
                rt.frame(1.0);
            }
            open(&mut rt, ServerTab::Overview);
            assert!(!whole(&rt) && ours(commands()).is_empty(), "only when it's looked at");
            open(&mut rt, ServerTab::Bans);
            assert_eq!(ours(commands()), again);
            assert!(!whole(&rt));
            // Refused again, and with the connection gone there's no asking.
            says(&mut rt, ServerMsg::Error { message: "slow down".into() });
            assert!(rt.find("bans/retry").is_some());
            let status = std::mem::replace(&mut rt.state.servers[0].status, Status::Connecting);
            open(&mut rt, ServerTab::Overview);
            open(&mut rt, ServerTab::Bans);
            assert!(rt.find("bans/retry").is_some() && ours(commands()).is_empty());
            rt.state.servers[0].status = status;
            open(&mut rt, ServerTab::Bans);
            assert_eq!(ours(commands()), again);
        }
        page(&mut rt, None, vec![ban("a", Some(10), "")], None);
        assert!(whole(&rt) && rt.find("bans/retry").is_none());
        // All here: no need to ask again.
        open(&mut rt, ServerTab::Overview);
        open(&mut rt, ServerTab::Bans);
        assert!(ours(commands()).is_empty());
    }

    /// The next identity may not be allowed to see who's banned, or to do what you were about to.
    #[test]
    fn switching_identity_forgets_bans_and_the_open_dialog() {
        for (what, uid) in [(Action::Kick, JUNIPER), (Action::Ban, ROOK), (Action::Unban, "a")] {
            let (mut rt, mut commands) = window(PROTOCOL_VERSION);
            rt.update(|s, _| s.open_server_settings(ServerTab::Bans));
            page(&mut rt, None, vec![ban("a", Some(10), "spam")], Some("a"));
            // Another server's list, looked at earlier.
            rt.state.servers[1].bans =
                BanList { list: vec![ban("b", Some(20), "links")], loaded: true, ..Default::default() };
            rt.update(|s, _| s.open_moderation(what, uid));
            assert!(rt.state.moderation.is_some(), "{what:?}");
            rt.state.moderation_reason = TextEdit::new("what they did");
            commands();

            rt.update(|s, _| s.apply(Event::IdentitySwitched));
            rt.frame(1.0);
            let nothing = |rt: &Runtime<State>| {
                rt.state.servers.iter().all(|s| s.bans.list.is_empty() && !s.bans.loaded && !s.bans.loading)
            };
            assert!(nothing(&rt) && rt.find("bans/a").is_none());
            assert!(rt.state.moderation.is_none() && rt.find("moderation").is_none());
            assert_eq!(rt.state.moderation_reason.text, "");
            // The page they'd asked for, and news, from the connection that's closing.
            page(&mut rt, Some("a"), vec![ban("c", Some(30), "")], Some("c"));
            says(&mut rt, ServerMsg::BanAdded(ban("d", Some(40), "")));
            assert!(nothing(&rt) && ours(commands()).is_empty(), "{what:?}");
        }
    }

    /// Someone banned who ranks level with you is listed, but not yours to let back in.
    #[test]
    fn lifting_a_ban_takes_outranking_them() {
        let (mut rt, mut commands) = window(PROTOCOL_VERSION);
        rt.update(|s, _| s.open_server_settings(ServerTab::Bans));
        let admin = rt.state.servers[0].roles.iter().find(|r| r.name == "Admin").unwrap().id;
        page(&mut rt, None, vec![Ban { roles: vec![admin], ..ban("a", Some(10), "") }], None);
        commands();
        click(&mut rt, "bans/a/unban");
        assert!(rt.state.moderation.is_none() && ours(commands()).is_empty());
    }

    /// You're told what happened and why, and nothing connects again until you say so.
    #[test]
    fn being_removed_says_why_and_waits_for_you() {
        for (banned, reason, shown) in [
            (true, "spam", Some("spam")),
            (false, "", None),
            // What older servers send for no reason.
            (false, bans::KICKED, None),
            (true, bans::BANNED, None),
        ] {
            let (mut rt, mut commands) = window(PROTOCOL_VERSION);
            rt.update(|s, _| {
                s.open_server_settings(ServerTab::Members);
                s.open_moderation(Action::Kick, JUNIPER);
            });
            says(&mut rt, ServerMsg::Kicked { reason: reason.into(), banned });
            event(&mut rt, ServerEvent::Disconnected { reason: "closed by the server".into() });
            assert!(rt.find("removed").is_some() && rt.find("moderation").is_none());
            assert_eq!(rt.state.page, Page::Server);
            let removed = rt.state.servers[0].removed.clone().unwrap();
            assert_eq!((removed.banned, removed.reason.as_deref()), (banned, shown));
            assert!(rt.state.error.is_none(), "said once");
            assert_eq!(rt.state.servers[0].retry.seconds_left(0), None, "no background attempt");
            rt.update(|s, _| s.retry_now(0));
            let connects = |c: Vec<Command>| c.iter().filter(|c| matches!(c, Command::Connect { .. })).count();
            assert_eq!(connects(commands()), 0);
            click(&mut rt, "removed/reconnect");
            assert_eq!(connects(commands()), 1);
            assert!(rt.find("removed").is_none());
            // Turned away again while the ban lasts.
            event(&mut rt, ServerEvent::Rejected(RejectReason::Banned { reason: reason.into() }));
            event(&mut rt, ServerEvent::Disconnected { reason: "rejected".into() });
            assert!(rt.find("removed").is_some());
            assert_eq!(rt.state.servers[0].retry.seconds_left(0), None);
        }
    }

    #[test]
    fn being_removed_while_looking_elsewhere_is_said_there() {
        let (mut rt, _commands) = window(PROTOCOL_VERSION);
        rt.update(|s, _| s.select(2));
        says(&mut rt, ServerMsg::Kicked { reason: "spam".into(), banned: true });
        let error = rt.state.error.clone().unwrap();
        assert!(error.contains("banned from") && error.ends_with("Reason: spam"), "{error}");
        assert!(rt.find("removed").is_none());
        rt.update(|s, _| s.select(0));
        rt.frame(1.0);
        assert!(rt.find("removed").is_some());
    }
}
