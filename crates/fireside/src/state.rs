//! App state and how core events and user actions change it. No drawing here.

use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use fireside_core::files::Post;
use fireside_core::notifications::{self, LoadError};
use fireside_core::store::{self, Bookmark, LocalUser, Settings, VoiceMode};
use fireside_core::{
    AudioDevice, Command, CoreHandle, Event, IdentitySummary, ImproveEvent, ServerEvent, UpdateEvent, VoiceStats,
    invite,
};
use fireside_proto::automod::HeldOutcome;
use fireside_proto::mention;
use fireside_proto::perms::{self, Hierarchy};
use fireside_proto::{
    AdminAction, Category, CategoryId, Channel, ChannelId, ChannelKind, ClientMsg, EVERYONE_ROLE, ImageHash,
    JoinMethod, MEMBER_LIST_VERSION, MassMention, Member, MessageId, NameColor, Permissions, Presence, RejectReason,
    Role, RoleColor, RoleIcon, RoleId, ServerInfo, ServerMsg, ServerUpdateState, SessionId, TextMessage, UserInfo,
    VoiceSettings, role_color, role_icon,
};
use rune::{
    AppHandle, FileDialogOptions, ImageCache, Key, KeyEvent, PointerPress, PopupAnchor, PopupItem, PopupMenu, Shortcut,
    ShortcutId, Taskbar, TextEdit, Tx, WindowHandle,
};
#[cfg(not(target_arch = "wasm32"))]
use rune::{GlobalShortcutEvent, ShortcutPhase};

use crate::channel_admin::{ChannelDialog, DialogKind, Dragged, DropSlot};
use crate::compose::{self, TabCycle, Target};
use crate::identities::Identities;
use crate::keybinds::{self, Action, key_label};
use crate::mic_test::{MicTest, StrongStopped};
use crate::pictures::Pictures;
use crate::profile::Lookup;
use crate::voice_chat;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Offline,
    Connecting,
    Online,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    /// The selected server's channels and chat.
    Server,
    /// Join a server.
    Add,
    UserSettings(UserTab),
    ServerSettings(ServerTab),
    /// Numbers for the voice connection.
    CallStats,
    /// Direct messages.
    Dms,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserTab {
    Profile,
    Identity,
    Voice,
    Keybinds,
    Updates,
    Privacy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerTab {
    Overview,
    Channels,
    /// The server's own emoji.
    Emoji,
    /// The server's soundboard sounds.
    Soundboard,
    /// Webhooks and apps.
    Integrations,
    Roles,
    /// Everyone who has connected, online or not, and their roles.
    Members,
    /// Who is banned, and lifting it.
    Bans,
    /// Who kicked or banned whom, and who changed which channels.
    Audit,
    /// Words that hold a message for a moderator.
    Automod,
    /// Which messages here alert you.
    Notifications,
    /// Per-server options that only affect this client.
    Local,
}

pub struct Server {
    pub bookmark: Bookmark,
    /// Privilege key from the invite, sent on every connect until one gets in: the server may turn
    /// you away before it looks at the key.
    pub pending_key: Option<String>,
    pub status: Status,
    pub info: Option<ServerInfo>,
    /// The server's protocol version when last connected (0 before the first time), as what's
    /// still on screen came from it. See [`Server::supports`].
    pub protocol: u32,
    /// This device's session.
    pub session: Option<SessionId>,
    /// Where [`Server::me`] last found this device in `users`; it checks before trusting it.
    me_at: Cell<usize>,
    pub channels: Vec<Channel>,
    pub categories: Vec<Category>,
    /// Categories folded shut in the sidebar, on this device only.
    pub collapsed: HashSet<CategoryId>,
    /// The member list's Offline section is folded shut, until the app closes.
    pub offline_collapsed: bool,
    /// Every session, one per device: someone connected from their phone and their PC is here
    /// twice. Lists of people use [`Server::people`].
    pub users: Vec<UserInfo>,
    /// Every role on the server, `@everyone` included, in no particular order.
    pub roles: Vec<Role>,
    /// The UID of the server's owner, if it has one (see [`crate::owner`]).
    pub owner: Option<String>,
    /// The role save that's still on its way, if there is one. There's never a second.
    pub role_save: Option<RoleSave>,
    pub messages: HashMap<ChannelId, Vec<TextMessage>>,
    /// Each channel's pinned messages, most recently pinned first, once fetched (see
    /// [`crate::pins`]).
    pub pins: HashMap<ChannelId, Vec<TextMessage>>,
    pub text_channel: Option<ChannelId>,
    /// While that's a voice channel's: the text channel that was open before.
    pub last_text: Option<ChannelId>,
    /// The channel that was open when another identity took over, if it was a voice channel. Until
    /// that one connects, there are no `channels` to look it up in.
    pub open_voice: Option<ChannelId>,
    /// Channels showing older messages, with a gap between those loaded and the newest (see
    /// [`crate::replies`]). New messages aren't added to these; each has the id of the latest that
    /// arrived since the last page was asked for (0 for none).
    pub detached: HashMap<ChannelId, MessageId>,
    /// The last switch of voice channel you asked for, until the server has dealt with it.
    pub(crate) voice_asked: Option<VoiceAsked>,
    /// Sessions transmitting voice right now.
    pub speaking: HashSet<SessionId>,
    /// Last non-fatal error from the server.
    pub notice: Option<String>,
    /// Who's typing in which channel.
    pub typing: crate::typing::Typers,
    /// Everyone who has connected, online or not: fetched on connecting to servers that allow it
    /// (see [`fireside_proto::MEMBER_LIST_VERSION`]) for the member list's offline section, and
    /// for the Members tab. Kept current from joins, leaves and member updates.
    pub members: Option<Vec<Member>>,
    /// Option sets of dry-run prunes sent and not yet answered, oldest first. Answers come back
    /// in order, so each `PruneResult` belongs to the front one.
    pub prune_queue: VecDeque<PruneOptions>,
    /// The latest dry-run count and the options it was for.
    pub prune_count: Option<(PruneOptions, u32)>,
    /// Outcome of the last real prune, shown on the Members tab.
    pub members_notice: Option<String>,
    /// Unread messages and mentions of you in each channel (see [`crate::reads`]).
    pub reads: crate::reads::Reads,
    /// `@here` messages that arrived while you were connected, or that the server says reached
    /// you. Only those ping you: `@here` means whoever is online when it's sent, so it doesn't
    /// flag history for latecomers.
    pub here_live: HashSet<MessageId>,
    /// When to try again in the background after losing the connection.
    pub retry: crate::reconnect::Retry,
    /// Your scheduled messages here, soonest first, as the server last listed them.
    pub scheduled: Vec<fireside_proto::ScheduledText>,
    /// What the server last said about updating itself, once an administrator asked. `Some(None)`
    /// while an answer is on its way.
    pub server_update: Option<Option<ServerUpdateState>>,
    /// Who's banned, while the Bans tab needs it.
    pub bans: crate::bans::BanList,
    /// The audit log, while its tab needs it.
    pub audit: crate::audit::AuditLog,
    /// Messages waiting for a moderator, and the words they're held for.
    pub automod: crate::automod::Automod,
    /// Yours, and everyone's while you may time people out.
    pub timeouts: crate::timeouts::Timeouts,
    /// You were kicked or banned, and haven't tried to connect since.
    pub removed: Option<crate::bans::Removed>,
    /// Your account at the server's provider, if it has one.
    pub sign_in: crate::sign_in::SignIn,
}

/// What a prune would cover: members unseen for `days`, and whether those holding roles count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneOptions {
    pub days: u32,
    pub include_roles: bool,
}

impl Server {
    /// Whether the server is new enough for a feature added in protocol version `since`. A
    /// client hides features the server lacks (see fireside-proto's docs on mixed versions).
    pub fn supports(&self, since: u32) -> bool {
        self.protocol >= since
    }

    /// Permissions the server is too old to know. It drops them from what it's sent and leaves
    /// alone any already on a role, so they're never offered, changed or sent there.
    pub fn unsupported_permissions(&self) -> Permissions {
        // Every permission added after `MIN_PROTOCOL_VERSION`, and when.
        [
            (perms::CHANNEL_PERMISSIONS_SINCE, Permissions::VIEW_CHANNELS),
            (fireside_proto::PINS_SINCE, Permissions::PIN_MESSAGES),
            (fireside_proto::reaction::SINCE, Permissions::ADD_REACTIONS),
            (fireside_proto::attachment::SINCE, Permissions::ATTACH_FILES),
            (perms::MANAGE_SOUNDBOARD_SINCE, Permissions::MANAGE_SOUNDBOARD),
            (fireside_proto::integration::SINCE, Permissions::MANAGE_WEBHOOKS),
            (fireside_proto::audit::SINCE, Permissions::VIEW_AUDIT_LOG),
            (fireside_proto::timeouts::SINCE, Permissions::TIMEOUT_MEMBERS),
        ]
        .into_iter()
        .filter(|&(since, _)| !self.supports(since))
        .fold(Permissions::NONE, |all, (_, perm)| all | perm)
    }

    /// The editor for `role`, showing a save of it that's still on its way as saved.
    pub fn edit_role(&self, role: &Role) -> RoleEditor {
        let sent = self.role_save.as_ref().map(|s| &s.sent).filter(|sent| sent.id == role.id);
        RoleEditor::of(sent.unwrap_or(role))
    }

    /// The largest file it takes on messages, if it takes them at all.
    pub fn takes_files(&self) -> Option<u64> {
        if !self.supports(fireside_proto::attachment::SINCE) {
            return None;
        }
        Some(self.info.as_ref()?.attachments?.max_bytes)
    }

    /// An older server's emoji come without ids: give them ids here, so its messages can be
    /// tagged as they're drawn (see [`fireside_proto::emoji::TOKENS_SINCE`]).
    fn number_old_emoji(&mut self) {
        if !self.supports(fireside_proto::emoji::TOKENS_SINCE)
            && let Some(info) = &mut self.info
        {
            for (e, id) in info.emoji.iter_mut().zip(1..) {
                e.id = id;
            }
        }
    }

    pub fn new(bookmark: Bookmark) -> Self {
        Self {
            bookmark,
            pending_key: None,
            status: Status::Offline,
            info: None,
            protocol: 0,
            session: None,
            me_at: Cell::new(0),
            channels: Vec::new(),
            categories: Vec::new(),
            collapsed: HashSet::new(),
            offline_collapsed: false,
            users: Vec::new(),
            roles: Vec::new(),
            owner: None,
            role_save: None,
            messages: HashMap::new(),
            pins: HashMap::new(),
            text_channel: None,
            last_text: None,
            open_voice: None,
            detached: HashMap::new(),
            voice_asked: None,
            speaking: HashSet::new(),
            notice: None,
            typing: Default::default(),
            members: None,
            prune_queue: VecDeque::new(),
            prune_count: None,
            members_notice: None,
            reads: Default::default(),
            here_live: HashSet::new(),
            retry: Default::default(),
            scheduled: Vec::new(),
            server_update: None,
            bans: Default::default(),
            audit: Default::default(),
            automod: Default::default(),
            timeouts: Default::default(),
            removed: None,
            sign_in: Default::default(),
        }
    }

    pub fn me(&self) -> Option<&UserInfo> {
        let session = self.session?;
        // Asked several times for each message drawn, so look where you were last time first.
        if let Some(me) = self.users.get(self.me_at.get()).filter(|u| u.session == session) {
            return Some(me);
        }
        let at = self.users.iter().position(|u| u.session == session)?;
        self.me_at.set(at);
        Some(&self.users[at])
    }

    /// Your effective permissions here. Nothing while offline, and next to nothing while you're timed
    /// out.
    pub fn perms(&self) -> Permissions {
        self.while_timed_out(self.me().map_or(Permissions::NONE, |u| u.permissions(&self.roles)))
    }

    /// May you do `p` here? The server decides for real; this only picks which controls to show.
    pub fn can(&self, p: Permissions) -> bool {
        self.perms().has(p)
    }

    /// What you may do in `channel`, after its overrides and any timeout. Nothing while offline or
    /// for a channel you don't have.
    pub fn channel_perms(&self, channel: ChannelId) -> Permissions {
        match (self.me(), self.channel(channel)) {
            (Some(me), Some(c)) => self.while_timed_out(me.channel_permissions(&self.roles, c)),
            _ => Permissions::NONE,
        }
    }

    /// May you do `p` in `channel`? Like [`Self::can`], it only picks which controls to show.
    pub fn can_in(&self, channel: ChannelId, p: Permissions) -> bool {
        self.channel_perms(channel).has(p)
    }

    /// Whether `user` has `SPEAK` in their voice channel. The server drops their voice if not,
    /// so they show as muted. Out of voice, or in a channel you can't see, counts as yes.
    pub fn may_speak(&self, user: &UserInfo) -> bool {
        match user.voice_channel.and_then(|id| self.channel(id)) {
            Some(c) => user.channel_permissions(&self.roles, c).has(Permissions::SPEAK),
            None => true,
        }
    }

    /// Your rank here, for comparing against roles and other members.
    pub fn hierarchy(&self) -> Hierarchy {
        match self.me() {
            Some(u) => u.hierarchy(&self.roles),
            None => Hierarchy { top: 0, perms: Permissions::NONE },
        }
    }

    /// May you moderate `user` (mute, deafen, kick, ban, change their roles)?
    pub fn outranks(&self, user: &UserInfo) -> bool {
        self.me().is_some_and(|me| me.uid != user.uid) && self.hierarchy().outranks_member(&user.hierarchy(&self.roles))
    }

    /// How the name of someone holding `roles` is coloured, or `None` for the default.
    pub fn name_color(&self, roles: &[RoleId]) -> Option<NameColor> {
        role_color::display_color(&self.roles, roles)
    }

    pub fn role(&self, id: RoleId) -> Option<&Role> {
        self.roles.iter().find(|r| r.id == id)
    }

    /// Roles from highest to lowest, `@everyone` last.
    pub fn sorted_roles(&self) -> Vec<&Role> {
        let mut list: Vec<&Role> = self.roles.iter().collect();
        list.sort_by_key(|r| (r.is_everyone(), std::cmp::Reverse(r.position), r.id));
        list
    }

    /// The first server settings tab you can use.
    pub fn default_settings_tab(&self) -> ServerTab {
        [
            ServerTab::Overview,
            ServerTab::Channels,
            ServerTab::Roles,
            ServerTab::Members,
            ServerTab::Bans,
            ServerTab::Audit,
            ServerTab::Automod,
            ServerTab::Emoji,
            ServerTab::Soundboard,
            ServerTab::Integrations,
        ]
        .into_iter()
        .find(|t| self.can_open_tab(*t))
        .unwrap_or(ServerTab::Local)
    }

    /// The tab that shows when `tab` is the open one: `Local` while you may not use it.
    pub fn shown_tab(&self, tab: ServerTab) -> ServerTab {
        if self.can_open_tab(tab) { tab } else { ServerTab::Local }
    }

    /// Whether a server settings tab has anything you're allowed to do.
    pub fn can_open_tab(&self, tab: ServerTab) -> bool {
        match tab {
            ServerTab::Overview => self.can(Permissions::EDIT_SERVER),
            ServerTab::Channels => {
                self.can(Permissions::CREATE_CHANNELS)
                    || self.can(Permissions::EDIT_CHANNELS)
                    || self.can(Permissions::DELETE_CHANNELS)
            }
            ServerTab::Emoji => self.can(Permissions::MANAGE_EMOJI),
            ServerTab::Soundboard => self.can_manage_sounds(),
            ServerTab::Integrations => self.can_integrate(),
            ServerTab::Roles => self.can(Permissions::MANAGE_ROLES) || self.is_mine(),
            ServerTab::Members => self.can(Permissions::ASSIGN_ROLES) || self.is_mine(),
            ServerTab::Bans => self.can(Permissions::BAN_MEMBERS) && self.supports(fireside_proto::bans::SINCE),
            ServerTab::Audit => self.can(Permissions::VIEW_AUDIT_LOG) && self.supports(fireside_proto::audit::SINCE),
            ServerTab::Automod => self.can(Permissions::EDIT_SERVER) && self.supports(fireside_proto::automod::SINCE),
            ServerTab::Notifications | ServerTab::Local => true,
        }
    }

    pub fn message(&self, channel: ChannelId, id: MessageId) -> Option<&TextMessage> {
        self.messages.get(&channel).and_then(|l| l.iter().find(|m| m.id == id))
    }

    /// Is `uid` you?
    pub fn is_my_uid(&self, uid: &str) -> bool {
        self.me().is_some_and(|me| me.uid == uid)
    }

    /// Does someone else's message ping you: by name (the sender picked you), through a role you
    /// hold, `@everyone`, or an `@here` sent while you were online?
    pub fn mentions_me(&self, message: &TextMessage) -> bool {
        let Some(me) = self.me() else { return false };
        me.uid != message.author_uid
            && (Self::names(me, message)
                || match message.mass {
                    Some(MassMention::Everyone) => true,
                    Some(MassMention::Here) => self.here_live.contains(&message.id),
                    None => false,
                })
    }

    /// Does a message ping `me` by name or through a role, whatever else it pings?
    pub(crate) fn names(me: &UserInfo, message: &TextMessage) -> bool {
        message.pings.contains(&me.uid) || message.role_pings.iter().any(|r| me.roles.contains(r))
    }

    /// Roles you may ping with `@Role`: mentionable ones, or all of them with `MENTION_EVERYONE`.
    /// Never `@everyone`.
    pub fn mentionable_roles(&self) -> Vec<&Role> {
        let any = self.can(Permissions::MENTION_EVERYONE);
        self.sorted_roles().into_iter().filter(|r| !r.is_everyone() && (any || r.mentionable)).collect()
    }

    /// The online user with this identity.
    pub fn user_by_uid(&self, uid: &str) -> Option<&UserInfo> {
        self.users.iter().find(|u| u.uid == uid)
    }

    /// The name of someone's highest role, if they have any besides `@everyone`.
    pub fn top_role_name(&self, user: &UserInfo) -> Option<&str> {
        self.sorted_roles().into_iter().find(|r| user.roles.contains(&r.id)).map(|r| r.name.as_str())
    }

    /// Does anyone else online share `user`'s nickname? (Their own other devices don't count.)
    pub fn name_is_shared(&self, user: &UserInfo) -> bool {
        self.users.iter().any(|u| u.uid != user.uid && mention::same_name(&u.nickname, &user.nickname))
    }

    /// May you change the roles of whoever holds `their_roles`? Needs `ASSIGN_ROLES`, and to
    /// outrank them unless it's you.
    pub fn can_assign_to(&self, uid: &str, their_roles: &[RoleId]) -> bool {
        self.can(Permissions::ASSIGN_ROLES)
            && (self.is_my_uid(uid) || self.hierarchy().outranks_member(&Hierarchy::of(&self.roles, their_roles)))
    }

    /// Roles you could give to or take from that person, highest first: those ranked below
    /// yours (never `@everyone`). Empty when you can't change their roles at all.
    pub fn assignable_roles(&self, uid: &str, their_roles: &[RoleId]) -> Vec<&Role> {
        if !self.can_assign_to(uid, their_roles) {
            return Vec::new();
        }
        let hierarchy = self.hierarchy();
        self.sorted_roles().into_iter().filter(|r| !r.is_everyone() && hierarchy.outranks_role(r)).collect()
    }

    /// Position of someone's highest role (0 with only `@everyone`).
    pub fn rank_of(&self, roles: &[RoleId]) -> i32 {
        self.roles.iter().filter(|r| roles.contains(&r.id)).map(|r| r.position).max().unwrap_or(0)
    }

    /// Everyone [`Self::online`] is true for. Ask this instead when checking a list of people:
    /// that looks through everyone each time.
    pub fn online_uids(&self) -> HashSet<&str> {
        let me = self.me().map(|me| me.uid.as_str());
        self.people()
            .into_iter()
            .filter(|u| u.shown_presence() != Presence::Invisible || me == Some(u.uid.as_str()))
            .map(|u| u.uid.as_str())
            .collect()
    }

    /// The members list in `sort` order. Ties fall back to name.
    pub fn sorted_members(&self, sort: MemberSort) -> Vec<&Member> {
        use std::cmp::Reverse;
        let Some(members) = &self.members else { return Vec::new() };
        let mut list: Vec<&Member> = members.iter().collect();
        let name = |m: &Member| m.nickname.to_lowercase();
        let online = match sort.column {
            MemberColumn::Activity | MemberColumn::LastSeen => self.online_uids(),
            _ => HashSet::new(),
        };
        let online = |m: &Member| online.contains(m.uid.as_str());
        // Online counts as seen right now.
        let seen = |m: &Member| if online(m) { i64::MAX } else { m.last_seen };
        match sort.column {
            MemberColumn::Activity => {
                list.sort_by_cached_key(|m| (!online(m), Reverse(self.rank_of(&m.roles)), name(m)))
            }
            MemberColumn::Name => list.sort_by_cached_key(|m| (name(m), m.uid.clone())),
            MemberColumn::Since => list.sort_by_cached_key(|m| (m.first_seen, name(m))),
            MemberColumn::LastSeen => list.sort_by_cached_key(|m| (seen(m), name(m))),
            MemberColumn::Join => list.sort_by_cached_key(|m| (join_order(&m.joined_via), name(m))),
            MemberColumn::Security => list.sort_by_cached_key(|m| (m.security_level, name(m))),
            MemberColumn::Roles => list.sort_by_cached_key(|m| (self.rank_of(&m.roles), m.roles.len(), name(m))),
        }
        if sort.descending {
            list.reverse();
        }
        list
    }

    /// The Members tab's search, sort and paging applied: who matches, and which page shows.
    pub fn member_page(&self, form: &ServerForm) -> MemberPage<'_> {
        let query = form.member_filter.text.trim().to_lowercase();
        let matches: Vec<&Member> =
            self.sorted_members(form.member_sort).into_iter().filter(|m| self.member_matches(m, &query)).collect();
        let size = form.member_page_size.max(1);
        let pages = matches.len().div_ceil(size).max(1);
        // A page number only holds for the search and sort it was picked under.
        let page = if form.member_page_for == (query.clone(), form.member_sort) { form.member_page } else { 0 };
        let page = page.min(pages - 1);
        let start = (page * size).min(matches.len());
        let end = (start + size).min(matches.len());
        MemberPage { matches, page, pages, start, end }
    }

    /// Case-insensitive match on nickname, UID or any role name they hold.
    pub fn member_matches(&self, m: &Member, query: &str) -> bool {
        query.is_empty()
            || m.nickname.to_lowercase().contains(query)
            || m.uid.to_lowercase().contains(query)
            || self.roles.iter().any(|r| m.roles.contains(&r.id) && r.name.to_lowercase().contains(query))
            || (self.is_owner(&m.uid) && "owner".starts_with(query))
    }

    /// Does someone with this identity show as connected right now? Someone invisible doesn't,
    /// even while in voice (you always do to yourself).
    pub fn online(&self, uid: &str) -> bool {
        self.presence(uid).is_some()
    }

    /// Members who show as offline (invisible ones included), by name. Empty until the list
    /// arrives.
    pub fn offline_members(&self) -> Vec<&Member> {
        let online = self.online_uids();
        let mut offline: Vec<&Member> =
            self.members.iter().flatten().filter(|m| !online.contains(m.uid.as_str())).collect();
        offline.sort_by_cached_key(|m| (m.nickname.to_lowercase(), m.uid.clone()));
        offline
    }

    /// The status to show for whoever is signed in as `uid`, or `None` if they show as offline.
    pub fn presence(&self, uid: &str) -> Option<Presence> {
        let u = self.person(uid)?;
        let shown = u.shown_presence();
        (shown != Presence::Invisible || self.is_me(u)).then_some(shown)
    }

    /// Drops people from the members list.
    fn remove_members(&mut self, uids: &[String]) {
        if let Some(list) = &mut self.members {
            list.retain(|m| !uids.contains(&m.uid));
        }
    }

    /// Brings the fetched members list up to date with a member's latest roles and profile.
    fn merge_member(
        &mut self,
        uid: &str,
        nickname: &str,
        avatar: Option<ImageHash>,
        roles: &[RoleId],
        first_seen: i64,
    ) {
        let Some(members) = &mut self.members else { return };
        match members.iter_mut().find(|m| m.uid == uid) {
            Some(m) => {
                m.nickname = nickname.to_owned();
                m.avatar = avatar;
                m.roles = roles.to_vec();
                m.first_seen = first_seen;
            }
            None => members.push(Member {
                uid: uid.to_owned(),
                nickname: nickname.to_owned(),
                avatar,
                roles: roles.to_vec(),
                first_seen,
                last_seen: unix_now(),
                banned: false,
                // Filled in properly by the next fetch.
                security_level: 0,
                joined_via: JoinMethod::Unknown,
            }),
        }
    }

    /// May you delete this message? Your own unless you're timed out; others' with
    /// `DELETE_MESSAGES`.
    pub fn can_delete(&self, message: &TextMessage) -> bool {
        let mine = self.me().is_some_and(|me| me.uid == message.author_uid);
        (mine && !self.timed_out()) || self.can(Permissions::DELETE_MESSAGES)
    }

    pub fn my_voice_channel(&self) -> Option<ChannelId> {
        self.me().and_then(|u| u.voice_channel)
    }

    /// The voice channel you'll be in once the server has dealt with what you asked for.
    pub fn voice_destination(&self) -> Option<ChannelId> {
        self.voice_asked.as_ref().map_or_else(|| self.my_voice_channel(), |asked| asked.to)
    }

    /// Whether you've asked to join or leave a voice channel and the server hasn't dealt with it.
    /// No camera or share starts meanwhile: only where you see that you are.
    pub fn switching_voice(&self) -> bool {
        self.voice_asked.is_some()
    }

    pub fn channel(&self, id: ChannelId) -> Option<&Channel> {
        self.channels.iter().find(|c| c.id == id)
    }

    pub fn user(&self, session: SessionId) -> Option<&UserInfo> {
        self.users.iter().find(|u| u.session == session)
    }

    /// Whether `u` is you, on this device or another one.
    pub fn is_me(&self, u: &UserInfo) -> bool {
        self.me().is_some_and(|me| me.uid == u.uid)
    }

    /// One entry per person, however many devices they're connected from (see
    /// [`fireside_proto::people`]): the device in voice if any, otherwise for you this device,
    /// otherwise their first. Nickname, avatar, profile and groups are the same on every device,
    /// so it only decides the voice state shown.
    pub fn people(&self) -> Vec<&UserInfo> {
        fireside_proto::people(&self.users, self.session)
    }

    /// The entry [`Server::people`] shows for whoever is signed in as `uid`.
    pub fn person(&self, uid: &str) -> Option<&UserInfo> {
        fireside_proto::people(self.users.iter().filter(|u| u.uid == uid), self.session).into_iter().next()
    }

    /// The entry [`Server::people`] shows for whoever owns `session`.
    pub fn person_of(&self, session: SessionId) -> Option<&UserInfo> {
        self.person(&self.user(session)?.uid)
    }

    pub fn icon(&self) -> Option<ImageHash> {
        self.info.as_ref().and_then(|i| i.icon)
    }

    fn fix_text_channel(&mut self) {
        let there = |id: &ChannelId| self.channel(*id).is_some_and(|c| self.has_chat(c));
        self.text_channel = self.text_channel.filter(there).or_else(|| self.landing_channel());
        if let Some(open) = self.text_channel {
            self.leave_for(open);
        }
    }
}

/// Latest report from a running identity search.
#[derive(Debug, Clone, PartialEq)]
pub struct ImproveStatus {
    pub running: bool,
    pub target: u8,
    pub tried: u64,
    pub rate: f64,
    pub expected_secs: Option<f64>,
    /// Set when a run ends: whether it reached the target.
    pub finished: Option<bool>,
}

/// Range the microphone test graph and the voice activity threshold cover, in dBFS.
pub const MIC_FLOOR_DB: f32 = -80.0;

/// Server settings form, filled when the page opens.
pub struct ServerForm {
    pub server: u64,
    pub name: TextEdit,
    pub motd: TextEdit,
    pub min_level: u8,
    pub icon: Option<ImageHash>,
    pub editing_channel: Option<ChannelId>,
    pub channel_name: TextEdit,
    pub channel_voice: VoiceSettings,
    pub new_channel: TextEdit,
    pub new_channel_kind: ChannelKind,
    /// The role open in the Roles tab.
    pub role: Option<RoleEditor>,
    /// Role ids known when "Create role" was pressed, so the new one can be selected when it
    /// arrives.
    pub creating_role: Option<Vec<RoleId>>,
    /// The Members tab's search box.
    pub member_filter: TextEdit,
    pub member_sort: MemberSort,
    /// Page (from 0) of the Members table, and the search and sort it was picked under: a new
    /// search or sort starts again from page one.
    pub member_page: usize,
    pub member_page_for: (String, MemberSort),
    pub member_page_size: usize,
    /// Members ticked for bulk role changes, by UID.
    pub member_selection: HashSet<String>,
    /// The Bans tab's search box, and how many rows it draws.
    pub ban_filter: TextEdit,
    pub bans_shown: usize,
    /// What's being added to AutoMod's list.
    pub automod_word: TextEdit,
    /// Why the server refused the last change made on this page, until dismissed.
    pub notice: Option<String>,
    /// That unsaved role edits can't be saved now, when the role editor isn't there to say it
    /// (see [`State::owner_changed`]). Apart from `notice`, so neither hides the other.
    pub lost_edits: Option<String>,
}

/// Rows per page offered on the Members tab.
pub const MEMBER_PAGE_SIZES: [usize; 4] = [12, 25, 50, 100];

/// A column the Members table can sort by. `Activity` is the default order, with no column
/// header of its own: online first, then by rank, then by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum MemberColumn {
    #[default]
    Activity,
    Name,
    Since,
    LastSeen,
    Join,
    Security,
    Roles,
}

impl MemberColumn {
    /// The direction a first click sorts in: names A to Z, join methods in [`join_order`]'s order,
    /// the rest biggest or newest first.
    fn first_descending(self) -> bool {
        !matches!(self, MemberColumn::Name | MemberColumn::Join | MemberColumn::Activity)
    }
}

/// How the Members tab orders people.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct MemberSort {
    pub column: MemberColumn,
    /// Largest, newest or Z first.
    pub descending: bool,
}

impl MemberSort {
    pub const ACTIVITY: Self = Self { column: MemberColumn::Activity, descending: false };

    /// A header click: sort by `column`, then flip it, then go back to the default order.
    pub fn clicked(self, column: MemberColumn) -> Self {
        let first = column.first_descending();
        if self.column != column {
            Self { column, descending: first }
        } else if self.descending == first {
            Self { column, descending: !first }
        } else {
            Self::ACTIVITY
        }
    }
}

/// One page of the Members table.
pub struct MemberPage<'a> {
    /// Everyone matching the search, in order.
    pub matches: Vec<&'a Member>,
    pub page: usize,
    pub pages: usize,
    /// `matches[start..end]` is this page.
    pub start: usize,
    pub end: usize,
}

impl MemberPage<'_> {
    pub fn rows(&self) -> &[&Member] {
        &self.matches[self.start..self.end]
    }
}

/// Groups join methods: invites, then privilege keys (by group and key), then unknown.
fn join_order(how: &JoinMethod) -> (u8, String) {
    match how {
        JoinMethod::Invite => (0, String::new()),
        JoinMethod::PrivilegeKey { key, group } => (1, format!("{group} {key}")),
        JoinMethod::Unknown => (2, String::new()),
    }
}

/// The Roles tab's editor for one role.
pub struct RoleEditor {
    pub id: RoleId,
    pub name: TextEdit,
    /// `#RRGGBB`, or empty for no colour. The swatches write here too.
    pub color: TextEdit,
    /// The same for the second colour, if it's a gradient.
    pub color_end: Option<TextEdit>,
    pub permissions: Permissions,
    pub hoist: bool,
    pub mentionable: bool,
    pub icon: Option<RoleIcon>,
    /// Choosing one of the server's emoji for the icon (see [`crate::ui::role_icon`]).
    pub picking_icon: bool,
    /// The role without the unsaved edits, for Reset and for telling whether there are any: what
    /// the server last said, or while a save of it is on its way, what was sent.
    pub base: Role,
}

/// A role save the server may not have handled yet. Kept with the server, so it's still known
/// when the editor it came from is gone.
///
/// A refusal is an error like any other, and an accepted save is a role list like those other
/// people's changes bring, which may not hold all that was sent. What says it's over, with its
/// outcome in the role list, is [`ServerMsg::RoleUpdateDone`]. Without one, the connection was
/// lost, and the next one brings the list.
///
/// Servers before [`role_icon::SINCE`] don't send that, so a question goes out right after the
/// save (see [`State::save_role`]). They handle a connection's requests one at a time and answer
/// this one whatever became of the save.
pub struct RoleSave {
    pub sent: Role,
    /// The role before it.
    before: Role,
    /// The question for an older server: a UID nobody has, which the answer repeats.
    pub end: Option<String>,
}

/// A switch of voice channel that's on its way. The server answers one with your new channel or an
/// error, which could also be about something else, or with nothing. So a question follows it, as
/// after a [`RoleSave`].
pub(crate) struct VoiceAsked {
    /// The channel you'll be in, or `None` when you leave.
    pub(crate) to: Option<ChannelId>,
    /// The question: a UID nobody has, which the answer repeats.
    end: String,
}

impl RoleSave {
    fn new(sent: Role, before: Role, server: &Server) -> Self {
        static SAVES: AtomicU64 = AtomicU64::new(0);
        let asks = !server.supports(role_icon::SINCE);
        let end = asks.then(|| format!("role-save-{}", SAVES.fetch_add(1, Ordering::Relaxed)));
        Self { sent, before, end }
    }
}

impl RoleEditor {
    pub fn of(role: &Role) -> Self {
        Self {
            id: role.id,
            name: TextEdit::new(&role.name),
            color: color_field(role.color),
            color_end: role.name_color().and_then(NameColor::end).map(|c| color_field(Some(c))),
            permissions: role.permissions,
            hoist: role.hoist,
            mentionable: role.mentionable,
            icon: role.icon,
            picking_icon: false,
            base: role.clone(),
        }
    }

    /// The server's `role` is this now. Fields you haven't changed follow it, permission by
    /// permission, so saving your own edits doesn't undo someone else's. `over` is the save of it
    /// that just ended, if one did. What `server` is too old for is always as it has it.
    fn follow(&mut self, role: &Role, over: Option<RoleSave>, server: &Server) {
        let unsupported = server.unsupported_permissions();
        let mut from = self.base.clone();
        if let Some(RoleSave { sent, before, .. }) = over {
            from = before;
            // What the role has of the save was saved; what you've changed since is unsaved. The
            // rest wasn't, and is unsaved again.
            if role.name == sent.name {
                from.name.clone_from(&sent.name);
            }
            if role.name_color() == sent.name_color() {
                (from.color, from.color_end) = (sent.color, sent.color_end);
            }
            let landed = !(role.permissions.0 ^ sent.permissions.0);
            from.permissions = Permissions((sent.permissions.0 & landed) | (from.permissions.0 & !landed));
            if role.hoist == sent.hoist {
                from.hoist = sent.hoist;
            }
            if role.mentionable == sent.mentionable {
                from.mentionable = sent.mentionable;
            }
            if role.icon == sent.icon {
                from.icon = sent.icon;
            }
        }
        if self.name.text == from.name && role.name != from.name {
            self.name = TextEdit::new(&role.name);
        }
        if self.name_color() == Some(from.name_color()) && role.name_color() != from.name_color() {
            let Self { color, color_end, .. } = Self::of(role);
            (self.color, self.color_end) = (color, color_end);
        }
        if !server.supports(role_color::SINCE) {
            self.color_end = None;
        }
        let flipped = (self.permissions.0 ^ from.permissions.0) & !unsupported.0;
        self.permissions = Permissions((role.permissions.0 & !flipped) | (self.permissions.0 & flipped));
        if self.hoist == from.hoist {
            self.hoist = role.hoist;
        }
        if self.mentionable == from.mentionable {
            self.mentionable = role.mentionable;
        }
        if self.icon == from.icon || !server.supports(role_icon::SINCE) {
            self.icon = role.icon;
        }
        self.base = role.clone();
    }

    /// The colour field, read: `Some(None)` for no colour, `None` when it isn't a colour.
    pub fn parsed_color(&self) -> Option<Option<RoleColor>> {
        parse_color(&self.color.text)
    }

    /// The colour or gradient as edited: `Some(None)` for the default, `None` when a field that
    /// needs a colour doesn't have one.
    pub fn name_color(&self) -> Option<Option<NameColor>> {
        let color = self.parsed_color()?;
        let Some(end) = &self.color_end else { return Some(NameColor::new(color, None)) };
        Some(Some(NameColor::Gradient(color?, parse_color(&end.text)??)))
    }

    /// Has `perm`'s switch been flipped?
    pub fn flipped(&self, perm: Permissions) -> bool {
        self.permissions.contains(perm) != self.base.permissions.contains(perm)
    }

    pub fn dirty(&self) -> bool {
        let saved = &self.base;
        self.name.text != saved.name
            || self.name_color() != Some(saved.name_color())
            || self.permissions != saved.permissions
            || self.hoist != saved.hoist
            || self.mentionable != saved.mentionable
            || self.icon != saved.icon
    }
}

fn color_field(color: Option<RoleColor>) -> TextEdit {
    TextEdit::new(color.map(color_hex).unwrap_or_default())
}

/// `0xRRGGBB` as `#RRGGBB`.
pub fn color_hex(color: RoleColor) -> String {
    format!("#{:06X}", color & 0xFF_FF_FF)
}

/// `#RRGGBB` or `RRGGBB` (or `#RGB`) to a colour; blank is no colour; anything else `None`.
pub fn parse_color(text: &str) -> Option<Option<RoleColor>> {
    let hex = text.trim();
    let hex = hex.strip_prefix('#').unwrap_or(hex);
    if hex.is_empty() {
        return Some(None);
    }
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match hex.len() {
        6 => u32::from_str_radix(hex, 16).ok().map(Some),
        3 => {
            let v = u32::from_str_radix(hex, 16).ok()?;
            let (r, g, b) = ((v >> 8) & 0xF, (v >> 4) & 0xF, v & 0xF);
            Some(Some(((r * 17) << 16) | ((g * 17) << 8) | (b * 17)))
        }
        _ => None,
    }
}

impl ServerForm {
    fn empty() -> Self {
        Self {
            server: 0,
            name: TextEdit::new(""),
            motd: TextEdit::new(""),
            min_level: fireside_core::DEFAULT_SECURITY_LEVEL,
            icon: None,
            editing_channel: None,
            channel_name: TextEdit::new(""),
            channel_voice: VoiceSettings::default(),
            new_channel: TextEdit::new(""),
            new_channel_kind: ChannelKind::Voice,
            role: None,
            creating_role: None,
            member_filter: TextEdit::new(""),
            member_sort: MemberSort::default(),
            member_page: 0,
            member_page_for: (String::new(), MemberSort::default()),
            member_page_size: MEMBER_PAGE_SIZES[0],
            member_selection: HashSet::new(),
            ban_filter: TextEdit::new(""),
            bans_shown: crate::bans::BANS_SHOWN,
            automod_word: TextEdit::new(""),
            notice: None,
            lost_edits: None,
        }
    }
}

pub struct State {
    pub me: IdentitySummary,
    pub servers: Vec<Server>,
    pub selected: Option<usize>,
    pub page: Page,
    pub add_input: TextEdit,
    pub add_error: Option<String>,
    /// First run in a browser: asking what to call you before connecting. See `welcome.rs`.
    pub welcome: Option<crate::welcome::Welcome>,
    pub draft: TextEdit,
    /// `None` in headless scenes, where nothing touches the network or disk.
    pub core: Option<CoreHandle>,
    pub servers_path: Option<PathBuf>,
    pub settings: Settings,
    pub settings_path: Option<PathBuf>,
    /// Which of those two files couldn't be read at startup. Another program may only have been
    /// holding them, so they aren't saved over.
    pub unread: Vec<PathBuf>,
    /// Latest self-update status; `None` until a check runs.
    pub update: Option<UpdateEvent>,
    pub image_cache: Option<ImageCache>,
    /// What the person is waiting for, if anything.
    pub waiting: Option<crate::files::Waiting>,
    /// A new profile picture being framed before it's uploaded.
    pub cropper: Option<crate::ui::cropper::Cropper>,
    pub images: Pictures,
    /// Which rows of the long lists are built.
    pub rows: crate::ui::rows::Lists,
    pub improve: Option<ImproveStatus>,
    /// Shown next to the app name in the title bar (`FIRESIDE_LABEL`), to tell dev clients apart.
    pub label: Option<String>,
    /// The local user is transmitting.
    pub local_speaking: bool,
    /// Last app-level error, shown as a dismissible bar. See [`State::show_error`].
    pub error: Option<String>,
    /// The core hasn't yet sent all it does at startup, which ends with the saved identities.
    pub starting: bool,
    pub nick_input: TextEdit,
    pub server_form: Option<ServerForm>,
    /// The microphone test, while it's running.
    pub mic_test: Option<MicTest>,
    /// Why the last one stopped by itself.
    pub mic_test_error: Option<String>,
    /// Strong noise suppression is chosen, but it stopped, so standard is in use. Not saved: the
    /// next start tries strong again.
    pub strong_stopped: Option<StrongStopped>,
    /// Registers global shortcuts. `None` in headless scenes.
    pub app: Option<AppHandle<State>>,
    shortcuts: Vec<ShortcutId>,
    /// In the browser, which can't register global shortcuts: the keybinds the page listens for
    /// itself while it has focus.
    #[cfg(target_arch = "wasm32")]
    page_keys: Vec<(Action, Shortcut)>,
    /// In the browser, the keybinds whose key is down (a hold to release, or a toggle not to
    /// repeat while the key auto-repeats).
    #[cfg(target_arch = "wasm32")]
    page_down: Vec<Action>,
    /// Why a keybind isn't working, shown under it.
    pub keybind_errors: HashMap<Action, String>,
    /// Waiting for a key press to become this keybind.
    pub recording: Option<Action>,
    /// Push to mute / push to deafen held right now.
    pub held_mute: bool,
    pub held_deaf: bool,
    /// The Identity page's copy button was pressed (until you leave the page).
    pub uid_copied: bool,
    /// Saved identities and the Identity page's import, export and delete state.
    pub identities: Identities,
    /// Audio device names (inputs, outputs), once the engine has listed them.
    pub audio_devices: Option<(Vec<AudioDevice>, Vec<AudioDevice>)>,
    /// Latest voice connection numbers and their recent history, while the call stats page is
    /// open.
    pub call_stats: CallStats,
    /// The menu that's open, which the window draws itself (see [`crate::ui::popup`]).
    #[cfg(target_os = "linux")]
    pub popup: Option<rune::PopupMenuRequest>,
    /// Channel and category dialog, opened from the sidebar's right-click menus.
    pub channel_dialog: ChannelDialog,
    /// Bookmark id of the server whose "Leave server?" confirmation is showing.
    pub confirm_leave: Option<u64>,
    /// Links to open in the browser, and the servers they're for (see [`crate::sign_in`]).
    pub sign_in_links: Vec<(u64, String)>,
    /// Your recovery code, and bringing an identity back with one.
    pub recovery: crate::recovery::Recovery,
    /// The "Kick, ban or unban them?" dialog, and the reason typed into it.
    pub moderation: Option<crate::bans::Moderation>,
    pub moderation_reason: TextEdit,
    /// How long a timeout, in the same dialog.
    pub moderation_length: crate::timeouts::Length,
    /// Sidebar drag in progress, and where dropping it would put it.
    pub dragging: Option<Dragged>,
    pub drop_slot: Option<DropSlot>,
    /// Images linked in chat, by URL.
    pub embeds: crate::ui::embeds::Embeds,
    /// The open profile card, if any.
    pub profile_card: Option<crate::profile::ProfileCard>,
    /// Bio, links and banner being edited in Settings → Profile.
    pub profile_form: crate::profile::ProfileForm,
    /// What servers said about people who aren't connected, by (server, UID).
    pub known_users: HashMap<(u64, String), crate::profile::Lookup>,
    /// Emoji picker, autocomplete and revealed spoilers in the chat view.
    pub chat: crate::ui::emoji_picker::ChatUi,
    /// Slow mode countdowns, by server and channel.
    pub slow_mode: crate::slow_mode::Cooldowns,
    /// Server settings → Emoji.
    pub emoji_admin: crate::ui::custom_emoji::EmojiAdmin,
    pub soundboard: crate::ui::soundboard::Soundboard,
    /// Webhooks, apps and their commands.
    pub integrations: crate::integrations::Integrations,
    /// GIF search: what each server offers, and the open picker.
    pub gifs: crate::ui::gif_picker::GifUi,
    /// Screen sharing: the picker, your share, and the one you watch.
    pub video: crate::video::VideoState,
    /// Direct message conversations.
    pub dms: crate::dms::Dms,
    /// The highest server id handed out, so a removed server's id isn't reused.
    last_server_id: u64,
    /// The last typing notice sent: to which server and channel, and when (Unix milliseconds).
    pub typing_sent: Option<((u64, ChannelId), i64)>,
    /// The chat message under the pointer, which shows its hover actions.
    pub hovered_message: Option<MessageId>,
    /// The main window, for taskbar flashes and badges. `None` in headless scenes.
    pub window: Option<WindowHandle>,
    /// The window is in the foreground. Mentions in the channel you're looking at only count
    /// while it is.
    pub window_focused: bool,
    /// Highlighted row in the `@` suggestion list, for the `@` and query it was picked under.
    pub mention_pick: Option<(usize, String, usize)>,
    /// Escape closed the `@` list for the `@` at this byte.
    pub mention_dismissed: Option<usize>,
    /// Tab completion in progress.
    pub tab_cycle: Option<TabCycle>,
    /// `(name, target)` for each person or role picked in the `@` list or the "who did you mean"
    /// list while writing this draft. Settles names that could mean more than one thing.
    pub chosen_pings: Vec<(String, Target)>,
    /// Drafts for voice channels' chats, which each have their own.
    pub(crate) voice_drafts: voice_chat::Drafts,
    /// Asking which person or role a name in the draft meant, before sending it.
    pub who: Option<WhoPicker>,
    /// The messages being answered, and jumps to the messages replies answer.
    pub replies: crate::replies::Replies,
    /// The "Send later" menu and the list of scheduled messages.
    pub schedule: crate::schedule::ScheduleUi,
    /// The pinned messages panel.
    pub pins: crate::pins::PinsUi,
    /// The search panel, and the search over your conversations.
    pub search: crate::search::SearchUi,
    pub mentions: crate::mentions::MentionsUi,
    /// The message being edited in place.
    pub edit: crate::editing::Editing,
    /// Files on messages, and those waiting to be sent.
    pub attach: crate::attach::Attach,
    /// Which messages alert you.
    pub notify: crate::notify::Notify,
    /// Voice messages being recorded, waiting to be sent, and playing.
    pub voice_messages: crate::voice_messages::VoiceMessages,
}

/// One row of the `@` or `#` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    Person { uid: String, nickname: String },
    Role { id: RoleId, name: String },
    Mass(MassMention),
    Channel { id: ChannelId, name: String },
}

impl Pick {
    /// What goes after the `@` or `#`.
    pub fn word(&self) -> &str {
        match self {
            Pick::Person { nickname, .. } => nickname,
            Pick::Role { name, .. } | Pick::Channel { name, .. } => name,
            Pick::Mass(m) => m.word(),
        }
    }
}

/// What the `@` or `#` list above the message box shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestions {
    /// Byte of the `@` or `#` being completed.
    pub at: usize,
    pub query: String,
    pub items: Vec<Pick>,
    /// Index into `items` that Tab or Enter would pick.
    pub picked: usize,
}

/// "Who did you mean by @name?": shown when a name in the draft fits several people online, or a
/// person and a role. Sending waits until you pick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WhoPicker {
    pub name: String,
    /// The people and roles it could mean.
    pub options: Vec<Target>,
    /// Index into `options`, or `options.len()` for all of them.
    pub picked: usize,
    /// The draft it was asked about. Editing the draft closes it.
    pub text: String,
    /// When the draft was to be scheduled for (Unix seconds), or `None` to send it now.
    pub send_at: Option<i64>,
}

/// Seconds of history the call stats graphs show.
pub const STATS_HISTORY: usize = 60;

/// One second of the voice connection, worked out from two snapshots.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StatsSample {
    pub rtt_ms: f32,
    pub out_bps: f32,
    pub in_bps: f32,
    pub out_pps: f32,
    pub in_pps: f32,
    /// QUIC packets lost on the way out, percent.
    pub out_loss: f32,
    /// Voice frames missing on the way in, percent.
    pub in_loss: f32,
}

#[derive(Debug, Clone, Default)]
pub struct CallStats {
    pub latest: Option<VoiceStats>,
    /// Oldest first, at most [`STATS_HISTORY`].
    pub history: VecDeque<StatsSample>,
    /// A snapshot has arrived since the page opened (`latest` may still be `None`: not in voice).
    pub heard: bool,
}

impl CallStats {
    fn push(&mut self, stats: Option<VoiceStats>) {
        self.heard = true;
        let Some(now) = stats else {
            self.latest = None;
            self.history.clear();
            return;
        };
        if let Some(before) = self.latest.as_ref().filter(|b| b.server == now.server && b.remote == now.remote) {
            let secs = crate::state::STATS_SECS;
            let rate = |a: u64, b: u64| a.saturating_sub(b) as f32 / secs;
            let percent = |part: u64, whole: u64| if whole == 0 { 0.0 } else { 100.0 * part as f32 / whole as f32 };
            let lost_in = now.voice_lost.saturating_sub(before.voice_lost);
            let got_in = now.voice_received.packets.saturating_sub(before.voice_received.packets);
            // The browser doesn't give the connection's own byte counts, so there it's voice's.
            let (sent, received) = if TRANSPORT_STATS {
                ((now.udp_sent.bytes, before.udp_sent.bytes), (now.udp_received.bytes, before.udp_received.bytes))
            } else {
                (
                    (now.voice_sent.bytes, before.voice_sent.bytes),
                    (now.voice_received.bytes, before.voice_received.bytes),
                )
            };
            self.history.push_back(StatsSample {
                rtt_ms: now.rtt.as_secs_f32() * 1000.0,
                out_bps: 8.0 * rate(sent.0, sent.1),
                in_bps: 8.0 * rate(received.0, received.1),
                out_pps: rate(now.voice_sent.packets, before.voice_sent.packets),
                in_pps: rate(now.voice_received.packets, before.voice_received.packets),
                out_loss: percent(
                    now.quic_lost.saturating_sub(before.quic_lost),
                    now.quic_sent.saturating_sub(before.quic_sent),
                ),
                in_loss: percent(lost_in, lost_in + got_in),
            });
            while self.history.len() > STATS_HISTORY {
                self.history.pop_front();
            }
        } else {
            self.history.clear();
        }
        self.latest = Some(now);
    }

    pub fn current(&self) -> StatsSample {
        let mut sample = self.history.back().copied().unwrap_or_default();
        if let Some(latest) = &self.latest {
            sample.rtt_ms = latest.rtt.as_secs_f32() * 1000.0;
        }
        sample
    }
}

/// Whether your voice is sent, for the call stats. Says why nothing is while you're alone, or the
/// zeros there would look like a fault.
pub fn microphone(st: &VoiceStats) -> &'static str {
    match (st.transmit, st.heard) {
        (false, _) => "Muted",
        (true, false) => "Not sending: nobody here can hear you",
        (true, true) => "Can transmit",
    }
}

/// Seconds between stats snapshots.
pub const STATS_SECS: f32 = 1.0;

/// Whether voice stats include the connection's own numbers (ping, packets lost, MTU). A
/// browser's WebTransport doesn't give them.
pub const TRANSPORT_STATS: bool = cfg!(not(target_arch = "wasm32"));

/// Shown on a server when joining voice on another device took this one out.
pub const VOICE_MOVED_NOTICE: &str = "You joined voice on another device, so this one left the call.";

// The count last put on the taskbar button: tests have no window to look at.
#[cfg(test)]
thread_local!(pub(crate) static BADGE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) });

impl State {
    pub fn new(
        me: IdentitySummary,
        bookmarks: Vec<Bookmark>,
        settings: Settings,
        core: Option<CoreHandle>,
        servers_path: Option<PathBuf>,
        settings_path: Option<PathBuf>,
    ) -> Self {
        let servers: Vec<Server> = bookmarks.into_iter().map(Server::new).collect();
        Self {
            nick_input: TextEdit::new(&me.nickname),
            me,
            selected: if servers.is_empty() { None } else { Some(0) },
            page: if servers.is_empty() { Page::Add } else { Page::Server },
            servers,
            add_input: TextEdit::new(""),
            add_error: None,
            welcome: None,
            draft: TextEdit::new(""),
            core,
            servers_path,
            settings,
            settings_path,
            unread: Vec::new(),
            update: None,
            image_cache: None,
            waiting: None,
            cropper: None,
            images: Pictures::default(),
            rows: Default::default(),
            improve: None,
            label: None,
            local_speaking: false,
            error: None,
            starting: true,
            server_form: None,
            mic_test: None,
            mic_test_error: None,
            strong_stopped: None,
            app: None,
            shortcuts: Vec::new(),
            #[cfg(target_arch = "wasm32")]
            page_keys: Vec::new(),
            #[cfg(target_arch = "wasm32")]
            page_down: Vec::new(),
            keybind_errors: HashMap::new(),
            recording: None,
            held_mute: false,
            held_deaf: false,
            uid_copied: false,
            identities: Identities::default(),
            audio_devices: None,
            call_stats: CallStats::default(),
            #[cfg(target_os = "linux")]
            popup: None,
            channel_dialog: ChannelDialog::default(),
            confirm_leave: None,
            sign_in_links: Vec::new(),
            recovery: Default::default(),
            moderation: None,
            moderation_reason: TextEdit::new(""),
            moderation_length: Default::default(),
            dragging: None,
            drop_slot: None,
            embeds: Default::default(),
            profile_card: None,
            profile_form: Default::default(),
            known_users: HashMap::new(),
            chat: Default::default(),
            slow_mode: Default::default(),
            emoji_admin: Default::default(),
            soundboard: Default::default(),
            integrations: Default::default(),
            gifs: Default::default(),
            video: Default::default(),
            dms: Default::default(),
            last_server_id: 0,
            typing_sent: None,
            hovered_message: None,
            edit: Default::default(),
            window: None,
            window_focused: true,
            mention_pick: None,
            mention_dismissed: None,
            chosen_pings: Vec::new(),
            voice_drafts: Default::default(),
            who: None,
            schedule: Default::default(),
            pins: Default::default(),
            search: Default::default(),
            mentions: Default::default(),
            tab_cycle: None,
            replies: Default::default(),
            attach: Default::default(),
            notify: Default::default(),
            voice_messages: Default::default(),
        }
    }

    pub fn command(&self, command: Command) {
        if let Some(core) = &self.core {
            core.send(command);
        }
    }

    pub fn current(&self) -> Option<&Server> {
        self.selected.and_then(|i| self.servers.get(i))
    }

    pub(crate) fn current_mut(&mut self) -> Option<&mut Server> {
        self.selected.and_then(|i| self.servers.get_mut(i))
    }

    /// The server where the local user is in a voice channel, if any.
    pub fn voice_server(&self) -> Option<&Server> {
        self.servers.iter().find(|s| s.my_voice_channel().is_some())
    }

    /// Whether a camera or share can start on `server` now (see [`Server::switching_voice`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn can_start_video(&self, server: u64) -> bool {
        self.servers.iter().any(|s| s.bookmark.id == server && !s.switching_voice())
    }

    /// The picture for `hash`, to draw now. One that isn't here is asked of the core, in case
    /// it was let go of to save memory (see [`Pictures`]), and draws once it's back. `None` too
    /// for one that couldn't be decoded, so whatever stands in for a missing picture shows.
    pub fn image(&self, hash: Option<ImageHash>) -> Option<&rune::Image> {
        let hash = hash?;
        let Some(image) = self.images.get(&hash) else {
            if self.images.ask(hash) {
                self.command(Command::WantImages(vec![hash]));
            }
            return None;
        };
        image.error().is_none().then_some(image)
    }

    /// Your `what` couldn't be loaded from `path` at startup, so it's what it is on a first run. Says
    /// so, and sees to it that the next save doesn't replace what's in the file.
    pub fn couldnt_load(&mut self, what: &str, path: PathBuf, e: &LoadError) {
        tracing::error!("loading {}: {e}", path.display());
        let kept = matches!(e, LoadError::Damaged(_)) && notifications::set_aside(&path).is_ok();
        let message = if kept {
            format!("Couldn't load your {what}, because the file is damaged. It's kept beside the new one.")
        } else {
            self.unread.push(path);
            format!("Couldn't load your {what}: {e}. Changes to it aren't saved until you restart Fireside.")
        };
        self.show_error(message);
    }

    /// Shows `message` in the error bar: after what's there during startup, when several things can
    /// go wrong before you see any, and in its place from then on.
    pub(crate) fn show_error(&mut self, message: String) {
        self.error = Some(match self.error.take() {
            Some(before) if self.starting => format!("{before} {message}"),
            _ => message,
        });
    }

    /// Whether `path` can be saved to, or why not.
    fn may_save(&self, path: &Path) -> Result<(), String> {
        if self.unread.iter().any(|unread| unread == path) {
            return Err("it couldn't be read when Fireside started. Restart Fireside to try again.".into());
        }
        Ok(())
    }

    fn save_bookmarks(&mut self) {
        let Some(path) = &self.servers_path else { return };
        let bookmarks: Vec<Bookmark> = self.servers.iter().map(|s| s.bookmark.clone()).collect();
        let save = || store::save_bookmarks(path, &bookmarks).map_err(|e| format!("{e:#}"));
        if let Err(why) = self.may_save(path).and_then(|()| save()) {
            self.show_error(format!("Couldn't save your server list: {why}"));
        }
    }

    pub(crate) fn save_settings(&mut self) {
        let Some(path) = &self.settings_path else { return };
        let save = || self.settings.save(path).map_err(|e| format!("{e:#}"));
        if let Err(why) = self.may_save(path).and_then(|()| save()) {
            self.show_error(format!("Couldn't save your settings: {why}"));
        }
    }

    /// Shows or hides the member list beside a server's chat.
    pub fn toggle_members(&mut self) {
        self.settings.show_members = !self.settings.show_members;
        self.save_settings();
    }

    // -----------------------------------------------------------------------------------------
    // Navigation

    pub fn select(&mut self, index: usize) {
        self.leave_voice_page();
        self.page = Page::Server;
        self.choose(index);
        self.mark_read();
    }

    /// Makes server `index` the selected one without showing its chat.
    pub(crate) fn choose(&mut self, index: usize) {
        if self.selected != Some(index) {
            self.hold_command();
            // Picks name people and roles on the server they were made on, where a voice channel's
            // draft stays.
            if !self.voice_drafts.in_use() {
                self.chosen_pings.clear();
            }
            self.who = None;
            // Back after looking elsewhere: only what's new since then is marked.
            if let Some(server) = self.servers.get_mut(index) {
                server.reads.line = None;
            }
        }
        self.selected = Some(index);
        self.settle_draft();
        self.request_history();
        self.restore_refused();
    }

    pub fn open_add(&mut self) {
        self.leave_voice_page();
        self.page = Page::Add;
        self.add_error = None;
    }

    pub fn open_user_settings(&mut self, tab: UserTab) {
        self.close_call_stats();
        self.uid_copied = false;
        self.identities.reset_page();
        if tab != UserTab::Keybinds {
            self.cancel_keybind_recording();
        }
        if tab == UserTab::Voice {
            self.command(Command::ListAudioDevices);
            self.drop_strong_bar();
        } else {
            self.leave_voice_page();
        }
        if !matches!(self.page, Page::UserSettings(_)) {
            self.nick_input = TextEdit::new(&self.me.nickname);
            self.profile_form = crate::profile::ProfileForm::new(&self.me.profile);
        }
        self.page = Page::UserSettings(tab);
    }

    pub fn open_server_settings(&mut self, tab: ServerTab) {
        self.leave_voice_page();
        if tab == ServerTab::Notifications {
            self.retry_notifications();
        }
        let Some(server) = self.current() else { return };
        let fresh = self.server_form.as_ref().is_none_or(|f| f.server != server.bookmark.id)
            || !matches!(self.page, Page::ServerSettings(_));
        if fresh {
            let info = server.info.clone();
            self.server_form = Some(ServerForm {
                server: server.bookmark.id,
                name: TextEdit::new(info.as_ref().map_or(server.bookmark.name.as_str(), |i| i.name.as_str())),
                motd: TextEdit::new(info.as_ref().map_or("", |i| i.motd.as_str())),
                min_level: info.as_ref().map_or(fireside_core::DEFAULT_SECURITY_LEVEL, |i| i.min_security_level),
                icon: info.as_ref().and_then(|i| i.icon),
                ..ServerForm::empty()
            });
            // Another server can have a sound with the same id, or an emoji of the same name.
            self.soundboard.renaming = None;
            self.emoji_admin.renaming = None;
        }
        // They were about something on the tab before.
        let form = self.form_mut();
        (form.notice, form.lost_edits) = (None, None);
        if tab == ServerTab::Members {
            // Fresh every time: offline members change while you're away.
            self.send(ClientMsg::FetchMembers);
        }
        if tab == ServerTab::Integrations {
            self.open_integrations();
        }
        if tab == ServerTab::Roles
            && let Some(server) = self.selected.and_then(|i| self.servers.get(i))
            && let Some(form) = &mut self.server_form
            && form.role.as_ref().is_none_or(|r| server.role(r.id).is_none())
        {
            // Start on the highest role you can edit, else the top one.
            let roles = server.sorted_roles();
            let pick = roles.iter().find(|r| !r.is_everyone() && server.may_edit_role(r)).or(roles.first());
            form.role = pick.map(|r| server.edit_role(r));
        }
        self.page = Page::ServerSettings(tab);
        if let Some(index) = self.selected {
            // Opening the tab again is another try at a list that didn't all come.
            if tab == ServerTab::Bans && self.servers[index].bans.failed {
                self.fetch_bans(index, None);
            }
            self.sync_bans(index);
            if tab == ServerTab::Audit && self.servers[index].audit.failed {
                self.fetch_audit(index);
            }
            self.sync_audit(index);
            if tab == ServerTab::Automod && self.servers[index].automod.words.failed {
                self.fetch_words(index);
            }
            self.sync_words(index);
            self.retry_timeouts(index);
        }
    }

    /// The server settings form, for text field bindings. Always present while the page shows.
    pub fn form_mut(&mut self) -> &mut ServerForm {
        self.server_form.get_or_insert_with(ServerForm::empty)
    }

    pub fn close_settings(&mut self) {
        self.leave_voice_page();
        self.page = if self.current().is_some() { Page::Server } else { Page::Add };
        self.mark_read();
    }

    // -----------------------------------------------------------------------------------------
    // Servers

    pub fn connect(&mut self, index: usize) {
        let Some(server) = self.servers.get_mut(index) else { return };
        server.status = Status::Connecting;
        server.removed = None;
        server.retry.attempting();
        server.voice_asked = None;
        let command = Command::Connect {
            server: server.bookmark.id,
            address: server.bookmark.address.clone(),
            fingerprint: server.bookmark.fingerprint.clone(),
            privilege_key: server.pending_key.clone(),
        };
        let id = server.bookmark.id;
        // What the last connection was asked won't be answered any more.
        self.known_users.retain(|(server, _), found| *server != id || !matches!(found, Lookup::Pending));
        self.streams_disconnected(id);
        // The core doesn't say that this ends the connection there was.
        self.attach.drop_originals(id);
        self.command(command);
    }

    pub fn connect_all(&mut self) {
        for i in 0..self.servers.len() {
            self.connect(i);
        }
    }

    pub fn reconnect_current(&mut self) {
        if let Some(i) = self.selected {
            self.connect(i);
        }
    }

    /// Takes an invite given at startup (`FIRESIDE_INVITE`): saves the server if it's new and
    /// queues its privilege key for the first connect. Call before [`Self::connect_all`].
    pub fn add_startup_invite(&mut self, link: &str) {
        let invite = match parse_invite(link) {
            Ok(invite) => invite,
            Err(e) => {
                tracing::warn!("ignoring FIRESIDE_INVITE: {e}");
                return;
            }
        };
        let i = match self.servers.iter().position(|s| s.bookmark.address.eq_ignore_ascii_case(&invite.address)) {
            Some(i) => i,
            None => self.add_server(invite.address, invite.fingerprint),
        };
        if invite.privilege_key.is_some() {
            self.servers[i].pending_key = invite.privilege_key;
        }
        if self.selected.is_none() {
            self.selected = Some(i);
            self.page = Page::Server;
        }
    }

    /// An id for a server that's being added. Never a removed server's: direct messages remember
    /// servers by id.
    fn new_server_id(&mut self) -> u64 {
        let now = web_time::SystemTime::now().duration_since(web_time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        let highest = self.servers.iter().map(|s| s.bookmark.id).max().unwrap_or(0).max(self.last_server_id);
        self.last_server_id = (highest + 1).max(now);
        self.last_server_id
    }

    fn add_server(&mut self, address: String, fingerprint: Option<String>) -> usize {
        let id = self.new_server_id();
        let name = address.rsplit_once(':').map_or(address.as_str(), |(h, _)| h).to_owned();
        self.servers.push(Server::new(Bookmark { id, name, address, fingerprint }));
        self.save_bookmarks();
        self.servers.len() - 1
    }

    /// Handles the "add a server" form.
    pub fn submit_add(&mut self) {
        let invite = match parse_invite(&self.add_input.text) {
            Ok(invite) => invite,
            Err(e) => {
                self.add_error = Some(e);
                return;
            }
        };
        if let Some(i) = self.servers.iter().position(|s| s.bookmark.address.eq_ignore_ascii_case(&invite.address)) {
            // Already saved: a new invite may carry a key to redeem.
            if invite.privilege_key.is_some() {
                self.servers[i].pending_key = invite.privilege_key;
                self.connect(i);
            }
            self.add_input.clear();
            self.select(i);
            return;
        }
        let index = self.add_server(invite.address, invite.fingerprint);
        self.servers[index].pending_key = invite.privilege_key;
        self.connect(index);
        self.add_input.clear();
        self.add_error = None;
        self.select(index);
    }

    /// Asks before leaving a server: the confirmation dialog takes it from there.
    pub fn ask_leave(&mut self, server: u64) {
        self.confirm_leave = Some(server);
    }

    /// Forgets a server and disconnects from it. If it was the one showing, the next one shows
    /// instead (or the "add a server" page when it was the last).
    pub fn remove_server(&mut self, id: u64) {
        let Some(i) = self.servers.iter().position(|s| s.bookmark.id == id) else { return };
        // Your draft goes along to the server that shows instead.
        self.hold_command();
        self.confirm_leave = None;
        self.moderation.take_if(|m| m.server == id);
        if self.channel_dialog.open.is_some_and(|(server, _)| server == id) {
            self.channel_dialog.open = None;
        }
        if self.profile_card.as_ref().is_some_and(|c| c.server == id) {
            self.profile_card = None;
        }
        // Now, not when the disconnect is reported: that's ignored once the server is gone.
        self.end_streams_on(id);
        self.servers.remove(i);
        self.forget_server_files(id);
        self.integrations.forget(id);
        self.forget_notifications(id);
        self.command(Command::CancelSignIn { server: id });
        self.command(Command::Disconnect { server: id });
        self.save_bookmarks();
        let Some(selected) = self.selected else { return };
        if selected > i {
            self.selected = Some(selected - 1);
        } else if selected == i {
            // Picks and the "who did you mean" list were for the server that's gone.
            self.chosen_pings.clear();
            self.who = None;
            let on_server = matches!(self.page, Page::Server | Page::ServerSettings(_));
            if self.servers.is_empty() {
                self.selected = None;
                if on_server {
                    self.page = Page::Add;
                }
            } else if on_server {
                self.select(i.min(self.servers.len() - 1));
            } else {
                self.selected = Some(i.min(self.servers.len() - 1));
            }
        }
        self.settle_draft();
        self.voice_drafts.forget(id);
        self.mark_read();
        self.sync_taskbar();
    }

    /// Right-click on a server in the rail.
    pub fn server_menu(&mut self, index: usize, at: PointerPress, tx: &mut Tx) {
        self.retry_notifications();
        let Some(server) = self.servers.get(index) else { return };
        let id = server.bookmark.id;
        let address = server.bookmark.address.clone();
        let menu = PopupMenu::new()
            .item(PopupItem::new("read", "Mark all as read").enabled(server.reads.any_unread()))
            .submenu("Notifications", self.notify_menu(server, None))
            .separator()
            .item(PopupItem::new("settings", "Server settings"))
            .item(PopupItem::new("reconnect", "Reconnect"))
            .item(PopupItem::new("copy-address", "Copy address"))
            .separator()
            .item(PopupItem::new("leave", "Leave server").destructive(true));
        tx.popup_menu(menu, at, move |s: &mut State, pick, tx| {
            // The list may have changed while the menu was open.
            let Some(i) = s.servers.iter().position(|sv| sv.bookmark.id == id) else { return };
            match pick {
                Some("settings") => {
                    // Already open for this server: keep its unsaved edits.
                    if s.selected == Some(i) && matches!(s.page, Page::ServerSettings(_)) {
                        return;
                    }
                    s.select(i);
                    let tab = s.servers[i].default_settings_tab();
                    s.open_server_settings(tab);
                }
                Some("read") => s.mark_all_read(i, None),
                Some("reconnect") => s.connect(i),
                Some("copy-address") => tx.copy(address.clone()),
                Some("leave") => s.ask_leave(id),
                Some(pick) => s.notify_pick(id, None, pick),
                None => {}
            }
        });
    }

    /// Shows a channel's messages, a voice channel's included (see [`crate::voice_chat`]): beside
    /// the call if that's the one on screen, otherwise in its place.
    pub fn select_text_channel(&mut self, channel: ChannelId) {
        self.hold_command();
        let beside = self.call_visible() && self.current().is_some_and(|s| s.my_voice_channel() == Some(channel));
        let Some(server) = self.current_mut() else { return };
        server.leave_for(channel);
        server.text_channel = Some(channel);
        server.reads.line.take_if(|l| l.channel != channel);
        // A channel opens on its newest messages, whatever was last looked at there. Offline, what's
        // loaded is all there is.
        if server.status == Status::Online && server.detached.remove(&channel).is_some() {
            server.messages.remove(&channel);
        }
        self.stop_editing();
        self.close_pins();
        if beside {
            // They have the chat's place while they're open.
            self.close_search();
            self.close_mentions();
        } else if self.call_visible() {
            self.close_call();
        }
        self.settle_draft();
        self.request_history();
        self.restore_refused();
        self.mark_read();
    }

    /// The server took away the text channel you were writing in (deleted it, or you can no
    /// longer see it) and another one is on screen now. A draft written for the old channel,
    /// maybe a private one, mustn't go to the new one with a stray Enter, so it's cleared, along
    /// with the `@` picks made for it, and the notice says so.
    fn text_channel_lost(&mut self, index: usize, name: Option<&str>, had_files: bool) {
        let had_draft = had_files || !self.draft.text.trim().is_empty();
        self.draft.clear();
        self.draft_edited();
        self.replies.to = None;
        self.forget_picks();
        // Without a name it was another identity's, which this one may not know of.
        let what = name.unwrap_or("The channel you were in");
        let mut notice = format!("{what} was removed, or you can no longer see it.");
        if had_draft {
            notice.push_str(" The message you were writing there was cleared.");
        }
        self.servers[index].notice = Some(notice);
        self.settle_draft();
        // A refused message saved for the new channel can come back now the box is empty.
        self.restore_refused();
    }

    // -----------------------------------------------------------------------------------------
    // Mentions

    /// The window came to the foreground or went to the background.
    pub fn window_focus(&mut self, focused: bool) {
        self.window_focused = focused;
        if focused {
            self.mark_read();
        } else {
            // It may be closed next, with something still waiting to be sent.
            for i in 0..self.servers.len() {
                self.sync_reads(i, true);
            }
        }
    }

    /// Shows the unread mention count on the taskbar button.
    pub(crate) fn sync_taskbar(&self) {
        let total: u32 = self.servers.iter().map(Server::ping_total).sum();
        #[cfg(test)]
        BADGE.set(total);
        let Some(window) = &self.window else { return };
        let what = if total == 1 { "1 unread mention".to_owned() } else { format!("{total} unread mentions") };
        window.set_taskbar(Taskbar::new().badge(total, what));
    }

    pub fn set_mention_sound(&mut self, on: bool) {
        self.settings.mention_sound = on;
        self.save_settings();
    }

    pub fn set_mention_flash(&mut self, on: bool) {
        self.settings.mention_flash = on;
        self.save_settings();
    }

    // -----------------------------------------------------------------------------------------
    // Presence

    /// You, as the selected server sees you, or else as the first server you're connected to.
    pub fn my_info(&self) -> Option<&UserInfo> {
        self.current().and_then(Server::me).or_else(|| self.servers.iter().find_map(Server::me))
    }

    /// Sets your status on every server you're connected to. Each server remembers it for your
    /// next connection, and shares it with your other devices there.
    pub fn set_presence(&mut self, presence: Presence) {
        for server in self.servers.iter().filter(|s| s.status == Status::Online) {
            let msg = ClientMsg::SetPresence { presence };
            self.command(Command::Send { server: server.bookmark.id, msg });
        }
    }

    /// The status to show for someone outside any one server (a direct message contact): the
    /// liveliest of what the servers you share show, or `None` if none shows them (they're
    /// offline, or invisible).
    pub fn presence_of(&self, uid: &str) -> Option<Presence> {
        let rank = |p: Presence| match p {
            Presence::Online => 3,
            Presence::DoNotDisturb => 2,
            Presence::Away => 1,
            Presence::Invisible => 0,
        };
        self.servers
            .iter()
            .filter_map(|s| s.person(uid))
            .map(UserInfo::shown_presence)
            .filter(|p| *p != Presence::Invisible)
            .max_by_key(|p| rank(*p))
    }

    /// The status picker, as a menu (right-click on your name at the bottom left).
    pub fn presence_menu(&mut self, at: PointerPress, tx: &mut Tx) {
        let Some(current) = self.my_info().map(|u| u.presence) else { return };
        let items = Presence::ALL.map(|p| PopupItem::new(p.key(), p.label()).checked(p == current));
        tx.popup_menu(PopupMenu::new().items(items), at, |s: &mut State, pick, _| {
            if let Some(presence) = pick.and_then(Presence::from_key) {
                s.set_presence(presence);
            }
        });
    }

    /// The list for the draft, of whichever of `@` and `#` is nearer before the caret.
    pub fn suggestions(&self) -> Option<Suggestions> {
        [self.mention_suggestions(), self.channel_suggestions()].into_iter().flatten().max_by_key(|list| list.at)
    }

    /// The `@` list for the draft: people online here (not you) whose nickname starts with what
    /// follows the `@` before the caret, each listed even when names repeat, then roles you may
    /// ping, then `@everyone` and `@here` if you may use them. `None` when it shouldn't show.
    fn mention_suggestions(&self) -> Option<Suggestions> {
        let server = self.current().filter(|s| s.status == Status::Online && s.text_channel.is_some())?;
        if !self.draft.focused || self.who_picker().is_some() {
            return None;
        }
        let (at, query) = compose::at_query(&self.draft.text, self.draft.focus)?;
        if self.mention_dismissed == Some(at) || self.in_chip(at) {
            return None;
        }
        let starts = |name: &str| mention::strip_prefix_ignore_case(name, query).is_some();
        let mut people: Vec<&UserInfo> =
            server.people().into_iter().filter(|u| !server.is_me(u) && starts(&u.nickname)).collect();
        // Exact matches first, then alphabetical; people sharing a name stay together.
        people.sort_by_cached_key(|u| {
            (!mention::same_name(&u.nickname, query), u.nickname.to_lowercase(), u.uid.clone())
        });
        let mut items: Vec<Pick> =
            people.into_iter().map(|u| Pick::Person { uid: u.uid.clone(), nickname: u.nickname.clone() }).collect();
        items.extend(
            server
                .mentionable_roles()
                .into_iter()
                .filter(|r| starts(&r.name))
                .map(|r| Pick::Role { id: r.id, name: r.name.clone() }),
        );
        items.truncate(compose::MAX_SUGGESTIONS);
        if server.can(Permissions::MENTION_EVERYONE) {
            items.extend(MassMention::ALL.into_iter().filter(|m| starts(m.word())).map(Pick::Mass));
        }
        if items.is_empty() {
            return None;
        }
        let picked = match &self.mention_pick {
            Some((a, q, i)) if *a == at && q == query => (*i).min(items.len() - 1),
            _ => 0,
        };
        Some(Suggestions { at, query: query.to_owned(), items, picked })
    }

    /// The "who did you mean" list, while it still applies to the draft.
    pub fn who_picker(&self) -> Option<&WhoPicker> {
        self.who.as_ref().filter(|w| w.text == self.draft.text)
    }

    /// Keys in the message box before it sees them: moving through and picking from the `@`
    /// list or the "who did you mean" list, and Tab completion. True when the key was used.
    pub fn mention_key(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        let m = event.mods;
        let plain = !(m.ctrl || m.alt || m.logo || m.cmd);
        self.forget_replaced_picks(event);
        if let Some(who) = self.who_picker() {
            let n = who.options.len() + 1;
            let picked = who.picked;
            let mut go = |s: &mut Self, index: usize| {
                if let Some(w) = &mut s.who {
                    w.picked = index;
                }
                tx.scroll_into_view(format!("chat/who-{index}"));
            };
            match event.key {
                Key::Up if plain => go(self, (picked + n - 1) % n),
                Key::Down if plain => go(self, (picked + 1) % n),
                Key::Tab | Key::Enter if plain && !m.shift => self.choose_who(picked),
                Key::Escape => self.who = None,
                _ => return false,
            }
            return true;
        }
        if let Some(list) = self.suggestions() {
            let n = list.items.len();
            let mut go = |s: &mut Self, index: usize| {
                s.mention_pick = Some((list.at, list.query.clone(), index));
                tx.scroll_into_view(format!("chat/suggestion-{index}"));
            };
            match event.key {
                Key::Up if plain => go(self, (list.picked + n - 1) % n),
                Key::Down if plain => go(self, (list.picked + 1) % n),
                Key::Tab | Key::Enter if plain && !m.shift => self.accept_mention(list.at, &list.items[list.picked]),
                Key::Escape => self.mention_dismissed = Some(list.at),
                _ => return false,
            }
            return true;
        }
        if event.key == Key::Tab && plain {
            return self.tab_complete(m.shift);
        }
        false
    }

    /// The message box holds something else now: what was picked and offered for it goes.
    pub(crate) fn forget_picks(&mut self) {
        self.mention_pick = None;
        self.mention_dismissed = None;
        self.tab_cycle = None;
        self.chosen_pings.clear();
        self.who = None;
    }

    /// A pick lasts only while the draft still mentions its name: deleting the mention forgets it,
    /// so typing the name again asks afresh. Called before the message box sees `event`; a key
    /// that replaces the selection (typing, deleting, cutting or pasting over it) counts as
    /// deleting what's selected.
    fn forget_replaced_picks(&mut self, event: &KeyEvent) {
        let (d, m) = (&self.draft, event.mods);
        let (lo, hi) = (d.anchor.min(d.focus), d.anchor.max(d.focus));
        let replaces = match &event.key {
            Key::Command(_) => event.is_command('v') || event.is_command('x'),
            Key::Text(_) => !(m.ctrl || m.cmd || m.alt || m.logo),
            Key::Backspace | Key::Delete => true,
            Key::Insert => m.shift,
            _ => false,
        };
        let rest = if lo < hi && replaces { format!("{}{}", &d.text[..lo], &d.text[hi..]) } else { d.text.clone() };
        self.chosen_pings.retain(|(name, _)| mention::mentions(&rest, name));
    }

    /// Swaps the `@query` before the caret for `@name `, remembering who was picked, or the
    /// `#query` for a link to the channel.
    pub fn accept_mention(&mut self, at: usize, pick: &Pick) {
        let caret = self.draft.focus;
        // Picks for a name the rest of the draft no longer mentions were deleted with it.
        let rest = format!("{}{}", &self.draft.text[..at], &self.draft.text[caret..]);
        self.chosen_pings.retain(|(name, _)| mention::mentions(&rest, name));
        if let Pick::Channel { id, name } = pick {
            self.insert_channel_link(at, *id, name);
        } else {
            self.draft.set_selection(at, caret);
            self.draft.insert(&format!("@{} ", pick.word()));
        }
        match pick {
            Pick::Person { uid, nickname } => self.chosen_pings.push((nickname.clone(), Target::Person(uid.clone()))),
            Pick::Role { id, name } => self.chosen_pings.push((name.clone(), Target::Role(*id))),
            Pick::Mass(_) | Pick::Channel { .. } => {}
        }
        self.mention_pick = None;
        self.tab_cycle = None;
    }

    /// Answers "who did you mean": `index` into its options, or past the end for all of them.
    /// Then tries sending again, which may ask about another name.
    pub fn choose_who(&mut self, index: usize) {
        let Some(who) = self.who.take() else { return };
        let chosen = match who.options.get(index) {
            Some(target) => vec![target.clone()],
            None => who.options.clone(),
        };
        self.chosen_pings.extend(chosen.into_iter().map(|target| (who.name.clone(), target)));
        self.submit_draft(who.send_at);
    }

    /// IRC-style Tab: completes the word before the caret to a nickname (`nick: ` at the start of
    /// the message), and further presses cycle through the other matches (Shift+Tab goes back).
    fn tab_complete(&mut self, back: bool) -> bool {
        let caret = self.draft.focus;
        let continuing =
            self.tab_cycle.take().filter(|c| c.text == self.draft.text && c.caret == caret && !c.names.is_empty());
        let mut cycle = match continuing {
            Some(mut c) => {
                let n = c.names.len();
                c.index = if back { (c.index + n - 1) % n } else { (c.index + 1) % n };
                c
            }
            None => {
                let Some(server) = self.current() else { return false };
                let Some((start, word)) = compose::word_before(&self.draft.text, caret) else { return false };
                if word.is_empty() {
                    return false;
                }
                if self.in_chip(start) {
                    return true;
                }
                let (at, prefix) = match word.strip_prefix('@') {
                    Some(rest) => (true, rest),
                    None => (false, word),
                };
                let people = server.people();
                let others = people.iter().filter(|u| !server.is_me(u));
                let names = compose::complete(prefix, others.map(|u| u.nickname.as_str()));
                if names.is_empty() {
                    // Nothing to complete; keep focus in the box rather than tabbing away.
                    return true;
                }
                let index = if back { names.len() - 1 } else { 0 };
                TabCycle { start, at, names, index, text: String::new(), caret: 0 }
            }
        };
        // A continuing cycle replaces its last completion, which ends at the caret.
        self.draft.set_selection(cycle.start, caret);
        self.draft.insert(&cycle.replacement());
        cycle.text = self.draft.text.clone();
        cycle.caret = self.draft.focus;
        self.tab_cycle = Some(cycle);
        true
    }

    pub(crate) fn request_history(&self) {
        let Some(server) = self.current() else { return };
        if let (Status::Online, Some(channel)) = (&server.status, server.text_channel)
            && !server.messages.contains_key(&channel)
        {
            self.send(ClientMsg::FetchHistory { channel });
        }
    }

    /// Sends a control message to the selected server.
    pub(crate) fn send(&self, msg: ClientMsg) {
        if let Some(server) = self.current() {
            self.command(Command::Send { server: server.bookmark.id, msg });
        }
    }

    /// Joins a voice channel, or opens the call view if you're already in it. Leaves voice on any
    /// other server first: you're in one voice channel at a time. What you send ends before the
    /// server is asked, so a camera that's still opening doesn't start in the channel you join.
    pub fn toggle_voice(&mut self, channel: ChannelId) {
        let Some(server) = self.current() else { return };
        if server.voice_destination() == Some(channel) {
            if !server.switching_voice() {
                self.video.call_open = Some(server.bookmark.id);
            }
            return;
        }
        if !server.can_in(channel, Permissions::CONNECT_VOICE) {
            if let Some(server) = self.current_mut() {
                server.notice = Some("You don't have permission to join this voice channel.".into());
            }
            return;
        }
        let here = server.bookmark.id;
        self.leave_voice_except(Some(here));
        self.ask_voice(here, Some(channel));
    }

    pub fn leave_voice(&mut self) {
        self.leave_voice_except(None);
    }

    /// Leaves voice on every server but `here`, also where you've only asked to join.
    fn leave_voice_except(&mut self, here: Option<u64>) {
        let elsewhere = self.servers.iter().filter(|s| Some(s.bookmark.id) != here && s.voice_destination().is_some());
        for server in elsewhere.map(|s| s.bookmark.id).collect::<Vec<_>>() {
            self.ask_voice(server, None);
        }
    }

    /// Asks `server` to put you in voice channel `to`, or in none.
    fn ask_voice(&mut self, server: u64, to: Option<ChannelId>) {
        static SWITCHES: AtomicU64 = AtomicU64::new(0);
        self.end_streams_on(server);
        let end = format!("voice-{}", SWITCHES.fetch_add(1, Ordering::Relaxed));
        if let Some(s) = self.servers.iter_mut().find(|s| s.bookmark.id == server) {
            s.voice_asked = Some(VoiceAsked { to, end: end.clone() });
        }
        let switch = to.map_or(ClientMsg::LeaveVoice, |channel| ClientMsg::JoinVoice { channel });
        self.command(Command::Send { server, msg: switch });
        self.command(Command::Send { server, msg: ClientMsg::FetchUser { uid: end } });
    }

    pub fn send_draft(&mut self) {
        self.submit_draft(None);
    }

    /// Sends the draft now, or with `send_at` (Unix seconds) has the server post it then.
    pub fn submit_draft(&mut self, send_at: Option<i64>) {
        // The server would refuse it. The draft stays for when that's over.
        if self.current().is_some_and(Server::timed_out) {
            return;
        }
        if self.run_draft(send_at) {
            return;
        }
        // `:fire:` → 🔥 as it's sent (the server's own emoji stay `:name:`); the body stays plain
        // text on the wire.
        let custom = crate::ui::custom_emoji::current(self);
        // Channels go by id, so a link's length and what it might ping don't depend on a name.
        let typed = self.current().map_or_else(|| self.draft.text.clone(), |s| s.links().message(&self.draft));
        let body = crate::ui::emoji::replace_shortcodes(typed.trim(), |name| {
            crate::ui::custom_emoji::find(custom, name).is_some()
        });
        let spot = self.channel_spot();
        // With files still being read, Enter waits for them.
        let Ok(files) = spot.map_or(Ok(false), |spot| self.files_ready(&spot)) else { return };
        if body.is_empty() && !files {
            return;
        }
        let Some(server) = self.current() else { return };
        let server_id = server.bookmark.id;
        let (Status::Online, Some(channel)) = (&server.status, server.text_channel) else { return };
        // Slow mode: Enter does nothing until the countdown ends, and the draft stays. (Scheduled
        // messages wait their turn on the server.)
        if send_at.is_none() && self.slow_mode_wait(crate::slow_mode::now_ms()).is_some() {
            return;
        }
        // The server would refuse it with an error; keep the draft and say why instead.
        if body.len() > fireside_proto::MAX_TEXT_LEN {
            if let Some(server) = self.current_mut() {
                server.notice =
                    Some(format!("That message is too long (over {} bytes).", fireside_proto::MAX_TEXT_LEN));
            }
            return;
        }
        // Likewise for what the server would refuse to schedule.
        if let Some(at) = send_at {
            use fireside_proto::scheduled::{MAX_SCHEDULED, check_time};
            let full = self.current().is_some_and(|s| s.scheduled.len() >= MAX_SCHEDULED);
            let refusal = if full {
                Some(format!("You can have at most {MAX_SCHEDULED} scheduled messages here."))
            } else if self.current_reply().is_some() {
                Some("Replies can't be scheduled yet. Remove the reply, or send it now.".to_owned())
            } else if files {
                Some("Files can't be scheduled yet. Remove them, or send it now.".to_owned())
            } else {
                check_time(at, crate::schedule::now().timestamp().as_second())
                    .err()
                    .map(|why| format!("Not scheduled: {why}."))
            };
            if let Some(refusal) = refusal {
                if let Some(server) = self.current_mut() {
                    server.notice = Some(refusal);
                }
                return;
            }
        }
        let Some(server) = self.current() else { return };
        let people: Vec<compose::Person> =
            server.people().into_iter().map(|u| compose::Person { uid: &u.uid, nickname: &u.nickname }).collect();
        let roles: Vec<compose::RoleName> =
            server.mentionable_roles().into_iter().map(|r| compose::RoleName { id: r.id, name: &r.name }).collect();
        let me = server.me().map(|u| u.uid.as_str());
        let pings = match compose::resolve(&body, &people, &roles, me, &self.chosen_pings) {
            compose::Resolved::Pings(pings) => pings,
            compose::Resolved::Ambiguous { name, options } => {
                self.who = Some(WhoPicker { name, options, picked: 0, text: self.draft.text.clone(), send_at });
                return;
            }
        };
        match send_at {
            None => {
                if !files {
                    self.slow_mode_sent(&body);
                }
                let reply = self.current_reply().cloned();
                let (reply_to, answered) = self.take_reply();
                let mut uids = pings.uids;
                // Pinging the person you answer, if the reply's "@ ON".
                if let Some(uid) = answered
                    && !uids.contains(&uid)
                {
                    uids.push(uid);
                }
                let role_pings = pings.roles;
                if files {
                    let post = Post { channel, body, pings: uids, role_pings, reply_to };
                    self.post_with_files(server_id, post, reply);
                } else {
                    let attachments = Vec::new();
                    self.send(ClientMsg::SendText { channel, body, pings: uids, role_pings, reply_to, attachments });
                }
                // Sent from further back: go to where it lands.
                self.show_latest();
            }
            Some(send_at) => self.send(ClientMsg::ScheduleText {
                channel,
                body,
                pings: pings.uids,
                role_pings: pings.roles,
                send_at,
            }),
        }
        // Your message ends the indicator others see, so typing again announces itself at once.
        self.typing_sent = None;
        self.draft.clear();
        self.restore_refused();
        self.forget_picks();
    }

    // -----------------------------------------------------------------------------------------
    // Voice state

    pub fn toggle_mute(&mut self) {
        if self.settings.self_deaf {
            // Unmuting while deafened undeafens too, like Discord.
            self.settings.self_deaf = false;
            self.settings.self_mute = false;
        } else {
            self.settings.self_mute = !self.settings.self_mute;
        }
        self.voice_state_changed();
    }

    pub fn toggle_deafen(&mut self) {
        self.settings.self_deaf = !self.settings.self_deaf;
        self.voice_state_changed();
    }

    fn voice_state_changed(&mut self) {
        self.save_settings();
        self.send_voice_state();
    }

    /// Tells the servers. The microphone test and recording a voice message count as muted, so
    /// nobody hears you.
    pub(crate) fn send_voice_state(&self) {
        self.command(Command::SetVoiceState {
            self_mute: self.settings.self_mute
                || self.settings.self_deaf
                || self.mic_test.is_some()
                || self.voice_messages.mutes()
                || self.held_mute
                || self.held_deaf,
            self_deaf: self.settings.self_deaf || self.held_deaf,
        });
    }

    /// Leaving Settings → Voice ends the mic test and any key recording.
    fn leave_voice_page(&mut self) {
        self.stop_mic_test();
        self.cancel_keybind_recording();
        self.close_call_stats();
    }

    pub fn open_call_stats(&mut self) {
        self.leave_voice_page();
        self.call_stats = CallStats::default();
        self.page = Page::CallStats;
        self.command(Command::WatchVoiceStats(true));
    }

    fn close_call_stats(&mut self) {
        if self.page == Page::CallStats {
            self.command(Command::WatchVoiceStats(false));
        }
    }

    /// Plain-text copy of the call stats.
    pub fn call_stats_report(&self) -> String {
        let Some(st) = &self.call_stats.latest else { return "Not in a voice channel.".into() };
        let now = self.call_stats.current();
        let server = self.servers.iter().find(|sv| sv.bookmark.id == st.server);
        let mut out = String::from("Fireside call stats\n");
        if let Some(sv) = server {
            out += &format!("Server: {} ({})\n", sv.bookmark.name, sv.bookmark.address);
        }
        if let Some(remote) = st.remote {
            out += &format!("Remote address: {remote}\n");
        }
        if let Some(ip) = st.local_ip {
            out += &format!("Local IP: {ip}\n");
        }
        if TRANSPORT_STATS {
            out += &format!("Ping: {:.0} ms (lowest {:.0} ms)\n", now.rtt_ms, st.min_rtt.as_secs_f32() * 1000.0);
        } else {
            out += "Protocol: WebTransport over HTTP/3\n";
        }
        out += &format!("Codec: {:?} at {} kbps\n", st.codec.codec, st.codec.bitrate / 1000);
        out += &format!("Microphone: {}\n", microphone(st));
        if TRANSPORT_STATS {
            out += &format!(
                "Out: {:.0} bps, {:.1} voice packets/s, {:.1}% lost\nIn: {:.0} bps, {:.1} voice packets/s, {:.1}% lost\n",
                now.out_bps, now.out_pps, now.out_loss, now.in_bps, now.in_pps, now.in_loss,
            );
        } else {
            out += &format!(
                "Out: {:.0} bps of voice, {:.1} voice packets/s\nIn: {:.0} bps of voice, {:.1} voice packets/s, {:.1}% lost\n",
                now.out_bps, now.out_pps, now.in_bps, now.in_pps, now.in_loss,
            );
        }
        out += &format!(
            "Voice sent: {} packets, {} bytes\nVoice received: {} packets, {} bytes, {} missing\nSend errors: {}\n",
            st.voice_sent.packets,
            st.voice_sent.bytes,
            st.voice_received.packets,
            st.voice_received.bytes,
            st.voice_lost,
            st.send_errors,
        );
        if TRANSPORT_STATS {
            out += &format!(
                "UDP sent: {} datagrams, {} bytes\nUDP received: {} datagrams, {} bytes\nQUIC packets: {} sent, {} lost\nMTU: {}, congestion window: {} bytes\n",
                st.udp_sent.packets,
                st.udp_sent.bytes,
                st.udp_received.packets,
                st.udp_received.bytes,
                st.quic_sent,
                st.quic_lost,
                st.mtu,
                st.congestion_window,
            );
        }
        out
    }

    /// Sets the voice activity threshold directly (dragging the line in the mic test).
    pub fn set_threshold(&mut self, db: f32) {
        // Adding 0 makes -0, which would show as "-0 dB", into 0.
        let db = db.clamp(MIC_FLOOR_DB, 0.0).round() + 0.0;
        if db.to_bits() != self.settings.voice_activity_threshold.to_bits() {
            self.settings.voice_activity_threshold = db;
            self.audio_settings_changed();
        }
    }

    pub fn toggle_hardware_encoding(&mut self) {
        self.settings.hardware_encoding = !self.settings.hardware_encoding;
        self.save_settings();
        self.command(Command::SetHardwareEncoding(self.settings.hardware_encoding));
    }

    pub fn toggle_hardware_decoding(&mut self) {
        self.settings.hardware_decoding = !self.settings.hardware_decoding;
        self.save_settings();
        self.command(Command::SetHardwareDecoding(self.settings.hardware_decoding));
    }

    pub fn set_voice_mode(&mut self, mode: VoiceMode) {
        self.settings.voice_mode = mode;
        self.save_settings();
        self.audio_settings_changed();
        self.sync_keybinds();
    }

    pub fn nudge_threshold(&mut self, delta: f32) {
        self.set_threshold(self.settings.voice_activity_threshold + delta);
        self.save_settings();
    }

    /// Hands mode, threshold and devices to the audio engine.
    fn audio_settings_changed(&self) {
        self.command(Command::SetAudio {
            mode: self.settings.voice_mode,
            vad_threshold_db: self.settings.voice_activity_threshold,
            input_device: self.settings.device(true),
            output_device: self.settings.device(false),
        });
    }

    /// Microphone (`input`) or speaker volume, 0.0 to 2.0, while dragging its slider.
    pub fn set_volume(&mut self, input: bool, volume: f32) {
        let volume = ((volume * 100.0).round() / 100.0).clamp(0.0, 2.0);
        let slot = if input { &mut self.settings.input_volume } else { &mut self.settings.output_volume };
        if *slot != volume {
            *slot = volume;
            self.command(Command::SetVolumes {
                input: self.settings.input_volume,
                output: self.settings.output_volume,
            });
        }
    }

    /// The microphones (`input`) or speakers there are, once listed.
    fn devices(&self, input: bool) -> &[AudioDevice] {
        match &self.audio_devices {
            Some((inputs, outputs)) => {
                if input {
                    inputs
                } else {
                    outputs
                }
            }
            None => &[],
        }
    }

    /// The chosen microphone (`input`) or speakers, as the picker calls them.
    pub fn chosen_device_label(&self, input: bool) -> String {
        let Some(chosen) = self.settings.device(input) else { return default_device_label(input).to_owned() };
        let devices = self.devices(input);
        match chosen.find(devices.iter().cloned().zip(devices)) {
            Some(device) => device_label(device, devices),
            None => chosen.name,
        }
    }

    /// Opens the microphone (`input`) or speaker picker under its dropdown.
    pub fn device_menu(&mut self, input: bool, anchor: &str, tx: &mut Tx) {
        // Refresh for next time: headsets come and go.
        self.command(Command::ListAudioDevices);
        let current = self.settings.device(input);
        let devices = self.devices(input).to_vec();
        let chosen = current.as_ref().and_then(|current| current.find(devices.iter().cloned().zip(0..)));
        let mut menu =
            PopupMenu::new().item(PopupItem::new("default", default_device_label(input)).checked(current.is_none()));
        if !devices.is_empty() {
            menu = menu.separator();
        }
        for (i, device) in devices.iter().enumerate() {
            let label = device_label(device, &devices);
            menu = menu.item(PopupItem::new(format!("{i}"), label).checked(chosen == Some(i)));
        }
        // A saved device that's unplugged right now stays listed, so it's clear what's chosen.
        if let Some(missing) = current.filter(|_| chosen.is_none()) {
            menu = menu.item(PopupItem::new("missing", format!("{} (not connected)", missing.name)).checked(true));
        }
        tx.popup_menu(menu, anchor.to_owned(), move |s: &mut State, pick, _| {
            let device = match pick {
                Some("default") => None,
                Some(i) => match i.parse::<usize>().ok().and_then(|i| devices.get(i)) {
                    Some(device) => Some(device.clone()),
                    None => return,
                },
                None => return,
            };
            s.settings.set_device(input, device);
            s.save_settings();
            s.audio_settings_changed();
        });
    }

    // -----------------------------------------------------------------------------------------
    // Keybinds

    /// Registers every bound keybind as a global shortcut, replacing what was registered. In
    /// the browser, which has no global shortcuts, the page listens for them itself while it
    /// has focus (see [`State::page_key_down`]).
    /// Push to talk only listens in push-to-talk mode, and nothing listens while a new key is
    /// being recorded (it would swallow the key).
    pub fn sync_keybinds(&mut self) {
        let Some(app) = self.app.clone() else { return };
        for id in self.shortcuts.drain(..) {
            let _ = app.unregister_shortcut(id);
        }
        #[cfg(target_arch = "wasm32")]
        {
            self.page_keys.clear();
            self.release_page_keys();
        }
        self.keybind_errors.clear();
        if self.settings.voice_mode != VoiceMode::PushToTalk || self.recording.is_some() {
            self.command(Command::PushToTalk(false));
        }
        if self.recording.is_some() {
            return;
        }
        for action in Action::ALL {
            let Some(key) = action.key(&self.settings).map(str::to_owned) else { continue };
            if action == Action::PushToTalk && self.settings.voice_mode != VoiceMode::PushToTalk {
                continue;
            }
            let shortcut = key.parse::<Shortcut>().and_then(|shortcut| shortcut.require_modifier().map(|()| shortcut));
            #[cfg(target_arch = "wasm32")]
            let registered = shortcut.map(|shortcut| self.page_keys.push((action, shortcut)));
            #[cfg(not(target_arch = "wasm32"))]
            let registered = shortcut.and_then(|shortcut| {
                if action.is_hold() {
                    app.register_hold_shortcut_named(
                        shortcut,
                        action.id(),
                        action.label(),
                        move |s: &mut State, event: GlobalShortcutEvent, _: &mut Tx| {
                            s.keybind_held(action, event.phase == ShortcutPhase::Pressed)
                        },
                    )
                } else {
                    app.register_shortcut_named(
                        shortcut,
                        action.id(),
                        action.label(),
                        move |s: &mut State, _: &mut Tx| s.keybind_pressed(action),
                    )
                }
                .map(|id| self.shortcuts.push(id))
            });
            if let Err(e) = registered {
                self.keybind_errors.insert(action, keybinds::error_message(&key, &e));
            }
        }
    }

    /// In the browser, a key going down anywhere on the page: runs the keybind it's bound to
    /// and takes the key. Returns `false` (the key goes on as usual) when it isn't bound, or
    /// while a new keybind is being recorded.
    #[cfg(target_arch = "wasm32")]
    pub fn page_key_down(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        if self.recording.is_some() {
            return false;
        }
        let Some(code) = tx.physical_key() else { return false };
        let Ok(chord) = Shortcut::from_physical_key(code, event.mods) else { return false };
        let Some(&(action, _)) = self.page_keys.iter().find(|(_, bound)| *bound == chord) else { return false };
        // Held down, the key repeats: act on the first press only.
        if !self.page_down.contains(&action) {
            self.page_down.push(action);
            if action.is_hold() {
                self.keybind_held(action, true);
            } else {
                self.keybind_pressed(action);
            }
        }
        true
    }

    /// In the browser, a key coming up: releases the keybinds held with it. Its modifiers may
    /// already be up, so this goes by the key alone.
    #[cfg(target_arch = "wasm32")]
    pub fn page_key_up(&mut self, tx: &mut Tx) -> bool {
        let Some(code) = tx.physical_key() else { return false };
        let released: Vec<Action> = self
            .page_keys
            .iter()
            .filter(|(action, bound)| bound.physical_key() == code && self.page_down.contains(action))
            .map(|(action, _)| *action)
            .collect();
        for &action in &released {
            self.page_down.retain(|a| *a != action);
            if action.is_hold() {
                self.keybind_held(action, false);
            }
        }
        !released.is_empty()
    }

    /// In the browser, lets go of every keybind held down: the page lost focus, so it won't
    /// hear the keys come up.
    #[cfg(target_arch = "wasm32")]
    pub fn release_page_keys(&mut self) {
        for action in std::mem::take(&mut self.page_down) {
            if action.is_hold() {
                self.keybind_held(action, false);
            }
        }
    }

    fn keybind_held(&mut self, action: Action, down: bool) {
        match action {
            Action::PushToTalk => self.command(Command::PushToTalk(down)),
            Action::PushToMute => {
                self.held_mute = down;
                self.send_voice_state();
            }
            Action::PushToDeafen => {
                self.held_deaf = down;
                self.send_voice_state();
            }
            Action::ToggleMute | Action::ToggleDeafen => {}
        }
    }

    fn keybind_pressed(&mut self, action: Action) {
        match action {
            Action::ToggleMute => self.toggle_mute(),
            Action::ToggleDeafen => self.toggle_deafen(),
            Action::PushToTalk | Action::PushToMute | Action::PushToDeafen => {}
        }
    }

    /// Waits for the next chord to bind to `action`.
    pub fn record_keybind(&mut self, action: Action) {
        self.recording = Some(action);
        self.sync_keybinds();
    }

    pub fn cancel_keybind_recording(&mut self) {
        if self.recording.take().is_some() {
            self.sync_keybinds();
        }
    }

    pub fn clear_keybind(&mut self, action: Action) {
        *action.key_mut(&mut self.settings) = None;
        self.recording = None;
        self.save_settings();
        self.sync_keybinds();
    }

    /// The app's key handler: while recording, the next chord becomes that keybind; otherwise
    /// Ctrl+R (Cmd+R on macOS) reloads the client.
    pub fn key(&mut self, event: &KeyEvent, tx: &mut Tx) -> bool {
        let m = event.mods;
        let Some(action) = self.recording else {
            // Reloading would lose what they wait for.
            if self.waiting.is_some() {
                return false;
            }
            if event.is_command('r') && !m.alt {
                self.reload();
                return true;
            }
            if event.is_command('f') && !m.alt && !m.shift {
                return self.find_key(tx);
            }
            return false;
        };
        if event.key == Key::Escape && !(m.ctrl || m.alt || m.shift || m.logo) {
            self.cancel_keybind_recording();
            return true;
        }
        let Some(code) = tx.physical_key() else { return true };
        let chord = match Shortcut::from_physical_key(code, m).and_then(|k| k.require_modifier().map(|()| k)) {
            Ok(shortcut) => shortcut.to_string(),
            Err(_) => {
                self.keybind_errors
                    .insert(action, "Hold Ctrl, Alt or Super with that key, or use an F key. Esc cancels.".into());
                return true;
            }
        };
        if let Some(other) = Action::ALL.into_iter().find(|a| *a != action && a.key(&self.settings) == Some(&chord)) {
            self.keybind_errors.insert(
                action,
                format!(
                    "{} is already {}. Choose another key, or clear that one first.",
                    key_label(&chord),
                    other.label()
                ),
            );
            return true;
        }
        *action.key_mut(&mut self.settings) = Some(chord);
        self.recording = None;
        self.save_settings();
        self.sync_keybinds();
        true
    }

    pub fn local_user(&self, uid: &str) -> LocalUser {
        self.settings.local_user(uid)
    }

    pub fn set_local_user(&mut self, uid: &str, user: LocalUser) {
        if user == LocalUser::default() {
            self.settings.local_users.remove(uid);
        } else {
            self.settings.local_users.insert(uid.to_owned(), user);
        }
        self.save_settings();
        self.command(Command::SetLocalUser { uid: uid.to_owned(), muted: user.muted, volume: user.volume });
    }

    // -----------------------------------------------------------------------------------------
    // Profile and identity

    pub fn save_nickname(&mut self) {
        let nick = self.nick_input.text.trim().to_owned();
        match fireside_proto::clean_nickname(&nick) {
            Some(nick) if nick != self.me.nickname => {
                self.command(Command::SetNickname(nick.clone()));
                // Show it right away; the core confirms with an Identity event.
                self.me.nickname = nick;
            }
            Some(_) => {}
            None => self.error = Some("Nicknames are 1 to 32 characters.".into()),
        }
    }

    /// Framed in the cropper (`ui::cropper`) before it's uploaded.
    pub fn pick_avatar(&mut self, tx: &mut Tx) {
        let asked = self.me.uid.clone();
        self.pick_file(tx, image_dialog("Choose a profile picture"), move |s, picked| match picked {
            // Picked for an identity that isn't in use any more.
            _ if s.me.uid != asked => {}
            Ok(picked) => s.open_cropper(picked.bytes),
            Err(why) => s.error = Some(why),
        });
    }

    pub fn clear_avatar(&mut self) {
        self.command(Command::SetAvatar(None));
    }

    pub fn nudge_target_level(&mut self, delta: i32) {
        let max = fireside_core::MAX_SECURITY_LEVEL as i32;
        let min = (self.me.security_level as i32 + 1).min(max);
        let shown = (self.settings.target_security_level as i32).clamp(min, max);
        self.settings.target_security_level = (shown + delta).clamp(min, max) as u8;
        self.save_settings();
    }

    pub fn start_improving(&mut self) {
        let target = self.settings.target_security_level.max(self.me.security_level.saturating_add(1));
        self.improve =
            Some(ImproveStatus { running: true, target, tried: 0, rate: 0.0, expected_secs: None, finished: None });
        self.command(Command::ImproveIdentity { target });
    }

    pub fn stop_improving(&mut self) {
        self.command(Command::StopImproving);
    }

    // -----------------------------------------------------------------------------------------
    // Updates

    pub fn check_for_update(&mut self) {
        if !matches!(self.update, Some(UpdateEvent::Checking | UpdateEvent::Installing { .. })) {
            self.command(Command::CheckForUpdate { manual: true });
        }
    }

    pub fn install_update(&mut self) {
        if matches!(self.update, Some(UpdateEvent::Available { .. } | UpdateEvent::InstallFailed(_))) {
            self.command(Command::InstallUpdate);
        }
    }

    /// Relaunches into the freshly installed version. Does nothing in headless scenes.
    pub fn restart_for_update(&mut self) {
        if self.core.is_some() && matches!(self.update, Some(UpdateEvent::Installed { .. })) {
            self.restart();
        }
    }

    /// Relaunches the client, as a browser reload would: a fresh process that reconnects to
    /// every server. Does nothing in headless scenes.
    pub fn reload(&mut self) {
        if self.core.is_some() {
            self.restart();
        }
    }

    fn restart(&mut self) {
        #[cfg(target_arch = "wasm32")]
        self.flush_reads();
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(core) = self.last_words() {
            core.finish();
        }
        crate::restart();
    }

    /// The app is about to end: tells the servers what's left to tell them, and gives up the core to
    /// wait for that with [`CoreHandle::finish`].
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn last_words(&mut self) -> Option<CoreHandle> {
        self.flush_reads();
        self.core.take()
    }

    pub fn set_auto_update(&mut self, on: bool) {
        self.settings.auto_update_check = on;
        self.save_settings();
        self.command(Command::SetAutoUpdateCheck(on));
    }

    // -----------------------------------------------------------------------------------------
    // Server administration

    pub fn admin(&mut self, action: AdminAction) {
        // What was refused before isn't about this.
        if let Some(form) = &mut self.server_form {
            form.notice = None;
        }
        self.send(ClientMsg::Admin(action));
    }

    /// [`Self::admin`] on a server that may not be the one on screen any more, for what took a
    /// moment to make.
    pub(crate) fn admin_on(&mut self, server: u64, action: AdminAction) {
        if let Some(form) = self.server_form.as_mut().filter(|f| f.server == server) {
            form.notice = None;
        }
        self.command(Command::Send { server, msg: ClientMsg::Admin(action) });
    }

    pub fn save_server_overview(&mut self) {
        let Some(form) = &self.server_form else { return };
        self.admin(AdminAction::UpdateServer {
            name: form.name.text.clone(),
            motd: form.motd.text.clone(),
            icon: form.icon,
            min_security_level: form.min_level,
        });
    }

    pub fn nudge_min_level(&mut self, delta: i32) {
        if let Some(form) = &mut self.server_form {
            let max = i32::from(fireside_proto::MAX_MIN_SECURITY_LEVEL);
            form.min_level = (form.min_level as i32 + delta).clamp(0, max) as u8;
        }
    }

    pub fn pick_server_icon(&mut self, tx: &mut Tx) {
        let Some(asked) = self.server_form.as_ref().map(|f| f.server) else { return };
        let limits = (fireside_proto::MAX_IMAGE_BYTES, ICON_SIDE);
        self.pick_server_image(tx, "Choose a server icon", limits, move |s, hash, _| {
            // Another server's settings may be open by now.
            if let Some(form) = s.server_form.as_mut().filter(|f| f.server == asked) {
                form.icon = Some(hash);
            }
        });
    }

    /// Asks for a picture the server will keep, shrunk if it has to be to at most `max_bytes` and
    /// `max_side` pixels, and hands `then` its hash, and its file's name without the extension,
    /// once it's ready to be uploaded.
    pub(crate) fn pick_server_image(
        &mut self,
        tx: &mut Tx,
        title: &str,
        (max_bytes, max_side): (usize, u32),
        then: impl FnOnce(&mut State, ImageHash, String) + Send + 'static,
    ) {
        self.pick_file(tx, image_dialog(title), move |s, picked| {
            let crate::files::Picked { stem, bytes } = match picked {
                Ok(picked) => picked,
                Err(why) => {
                    s.error = Some(why);
                    return;
                }
            };
            // A big photo takes a moment to shrink.
            s.wait_for(
                "Preparing the picture…",
                move || fit_picked_image(bytes, max_bytes, max_side),
                move |s, fitted| match fitted {
                    Ok((hash, bytes)) => {
                        if let Some(cache) = &s.image_cache {
                            s.images.load(cache, hash, bytes.as_slice());
                        }
                        s.command(Command::StoreImage(bytes));
                        then(s, hash, stem);
                    }
                    Err(why) => s.error = Some(format!("Can't use that picture: {why}.")),
                },
            );
        });
    }

    pub fn clear_server_icon(&mut self) {
        if let Some(form) = &mut self.server_form {
            form.icon = None;
        }
    }

    pub fn edit_channel(&mut self, id: ChannelId) {
        let Some(channel) = self.current().and_then(|s| s.channel(id)).cloned() else { return };
        if let Some(form) = &mut self.server_form {
            form.editing_channel = Some(id);
            form.channel_name = TextEdit::new(&channel.name);
            form.channel_voice = channel.voice;
        }
    }

    pub fn set_channel_voice(&mut self, voice: VoiceSettings) {
        if let Some(form) = &mut self.server_form {
            form.channel_voice = voice.clamped();
        }
    }

    pub fn save_channel(&mut self) {
        let Some(form) = &mut self.server_form else { return };
        let Some(channel) = form.editing_channel.take() else { return };
        let name = form.channel_name.text.clone();
        let voice = form.channel_voice;
        // That page doesn't edit topics or slow mode; keep whatever the channel has.
        let Some(c) = self.current().and_then(|s| s.channel(channel)) else { return };
        let (topic, slow_mode_secs) = (c.topic.clone(), c.slow_mode_secs);
        self.admin(AdminAction::UpdateChannel { channel, name, voice, topic, slow_mode_secs });
    }

    pub fn cancel_channel_edit(&mut self) {
        if let Some(form) = &mut self.server_form {
            form.editing_channel = None;
        }
    }

    pub fn delete_channel(&mut self, channel: ChannelId) {
        self.admin(AdminAction::DeleteChannel { channel });
        if let Some(form) = &mut self.server_form
            && form.editing_channel == Some(channel)
        {
            form.editing_channel = None;
        }
    }

    pub fn create_channel(&mut self) {
        let Some(form) = &mut self.server_form else { return };
        let name = form.new_channel.text.trim().to_owned();
        if name.is_empty() {
            return;
        }
        let kind = form.new_channel_kind;
        form.new_channel.clear();
        self.admin(AdminAction::CreateChannel { name, kind, category: None });
    }

    /// Right-click menu on a person: local mute and volume for everyone, then whatever
    /// moderation and roles your permissions and rank allow.
    pub fn user_menu(&mut self, session: SessionId, at: PointerPress, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let Some(user) = server.person_of(session) else { return };
        // Any of your devices: you can't message, mute or kick yourself.
        let is_me = server.is_me(user);
        let session = user.session;
        let outranks = server.outranks(user);
        let local = self.local_user(&user.uid);
        let mut menu = PopupMenu::new()
            .item(PopupItem::new("joined", format!("Member since {}", crate::ui::date(user.first_seen))).enabled(false))
            .separator();
        if !is_me {
            menu = menu.item(PopupItem::new("message", "Message")).separator();
            menu = menu.item(PopupItem::new("local-mute", "Mute for me").checked(local.muted));
            let volumes = [25, 50, 75, 100, 150, 200].map(|pct| {
                let checked = (local.volume * 100.0).round() as i32 == pct;
                PopupItem::new(format!("volume-{pct}"), format!("{pct}%")).checked(checked)
            });
            menu = menu.submenu("Volume", PopupMenu::new().items(volumes));
        }
        if let Some(roles) = role_menu(server, &user.uid, &user.roles) {
            menu = menu.separator().submenu("Roles", roles);
        }
        if outranks {
            let mute = server.can(Permissions::MUTE_MEMBERS);
            let deaf = server.can(Permissions::DEAFEN_MEMBERS);
            let disconnect = server.can(Permissions::DISCONNECT_MEMBERS) && user.voice_channel.is_some();
            if mute || deaf || disconnect {
                menu = menu.separator();
            }
            if mute {
                menu = menu.item(PopupItem::new("server-mute", "Server mute").checked(user.voice.server_mute));
            }
            if deaf {
                menu = menu.item(PopupItem::new("server-deaf", "Server deafen").checked(user.voice.server_deaf));
            }
            if disconnect {
                menu = menu.item(PopupItem::new("disconnect-voice", "Disconnect from voice"));
            }
        }
        let moderate = server.moderation_items(&user.uid, &user.nickname);
        if !moderate.is_empty() {
            menu = menu.separator().items(moderate);
        }
        menu = menu.separator().item(PopupItem::new("copy-uid", "Copy identity UID"));
        let uid = user.uid.clone();
        let voice = user.voice;
        let server_id = server.bookmark.id;
        tx.popup_menu(menu, at, move |s: &mut State, pick, tx| {
            let Some(pick) = pick else { return };
            let mut local = s.local_user(&uid);
            match pick {
                "local-mute" => {
                    local.muted = !local.muted;
                    s.set_local_user(&uid, local);
                }
                "server-mute" => s.admin(AdminAction::SetUserVoice {
                    session,
                    server_mute: !voice.server_mute,
                    server_deaf: voice.server_deaf,
                }),
                "server-deaf" => s.admin(AdminAction::SetUserVoice {
                    session,
                    server_mute: voice.server_mute,
                    server_deaf: !voice.server_deaf,
                }),
                "disconnect-voice" => s.admin(AdminAction::DisconnectVoice { session }),
                _ if crate::bans::Action::picked(pick).is_some() => s.moderation_pick(pick, &uid, tx),
                "copy-uid" => tx.copy(uid.clone()),
                "message" => s.message_user(server_id, uid.clone()),
                other => {
                    if let Some((id, granted)) = parse_role_pick(other) {
                        s.set_member_role(&uid, id, granted);
                    } else if let Some(pct) = other.strip_prefix("volume-").and_then(|p| p.parse::<f32>().ok()) {
                        local.volume = pct / 100.0;
                        s.set_local_user(&uid, local);
                    }
                }
            }
        });
    }

    /// Gives or takes a role, online or not. The server answers with `MemberUpdated`.
    pub fn set_member_role(&mut self, uid: &str, role: RoleId, granted: bool) {
        if role != EVERYONE_ROLE {
            self.admin(AdminAction::SetMemberRole { uid: uid.to_owned(), role, granted });
        }
    }

    // -----------------------------------------------------------------------------------------
    // Members tab

    /// A column header was clicked: sort by it, flip it, or go back to the default order.
    pub fn sort_members_by(&mut self, column: MemberColumn) {
        let form = self.form_mut();
        form.member_sort = form.member_sort.clicked(column);
        form.member_page = 0;
    }

    /// Shows page `page` (from 0) for the current search and sort.
    pub fn set_member_page(&mut self, page: usize) {
        let form = self.form_mut();
        form.member_page = page;
        form.member_page_for = (form.member_filter.text.trim().to_lowercase(), form.member_sort);
    }

    /// Rows-per-page menu under its dropdown.
    pub fn member_page_size_menu(&mut self, anchor: &str, tx: &mut Tx) {
        let current = self.form_mut().member_page_size;
        let items = MEMBER_PAGE_SIZES.map(|n| PopupItem::new(n.to_string(), n.to_string()).checked(n == current));
        tx.popup_menu(PopupMenu::new().items(items), anchor.to_owned(), |s: &mut State, pick, _| {
            if let Some(n) = pick.and_then(|p| p.parse::<usize>().ok()) {
                s.form_mut().member_page_size = n;
                s.set_member_page(0);
            }
        });
    }

    pub fn toggle_member_selected(&mut self, uid: &str) {
        let selection = &mut self.form_mut().member_selection;
        if !selection.remove(uid) {
            selection.insert(uid.to_owned());
        }
    }

    /// The header checkbox: selects everyone selectable on the current page, or clears them if
    /// they're all selected already.
    pub fn toggle_member_page_selected(&mut self) {
        let Some(index) = self.selected else { return };
        let Some(form) = self.server_form.as_ref() else { return };
        let server = &self.servers[index];
        let page = server.member_page(form);
        let selectable: Vec<String> =
            page.rows().iter().filter(|m| server.can_assign_to(&m.uid, &m.roles)).map(|m| m.uid.clone()).collect();
        let selection = &mut self.form_mut().member_selection;
        if selectable.iter().all(|uid| selection.contains(uid)) {
            for uid in &selectable {
                selection.remove(uid);
            }
        } else {
            selection.extend(selectable);
        }
    }

    pub fn clear_member_selection(&mut self) {
        self.form_mut().member_selection.clear();
    }

    /// The selected members you may still change, with their current roles.
    pub fn selected_members(&self) -> Vec<(String, Vec<RoleId>)> {
        let (Some(server), Some(form)) = (self.current(), self.server_form.as_ref()) else { return Vec::new() };
        server
            .members
            .iter()
            .flatten()
            .filter(|m| form.member_selection.contains(&m.uid) && server.can_assign_to(&m.uid, &m.roles))
            .map(|m| (m.uid.clone(), m.roles.clone()))
            .collect()
    }

    /// Bulk "Add role" (`granted`) or "Remove role" menu: roles you outrank that would change
    /// someone in the selection.
    pub fn bulk_role_menu(&mut self, granted: bool, anchor: &str, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let selected = self.selected_members();
        let hierarchy = server.hierarchy();
        let items: Vec<PopupItem> = server
            .sorted_roles()
            .into_iter()
            .filter(|r| !r.is_everyone() && hierarchy.outranks_role(r))
            .filter_map(|r| {
                let changes = selected.iter().filter(|(_, roles)| roles.contains(&r.id) != granted).count();
                (changes > 0).then(|| PopupItem::new(r.id.to_string(), format!("{} ({changes})", r.name)))
            })
            .collect();
        let menu = if items.is_empty() {
            let why = if granted { "Everyone selected has every role" } else { "Nobody selected has a role" };
            PopupMenu::new().item(PopupItem::new("none", why).enabled(false))
        } else {
            PopupMenu::new().items(items)
        };
        tx.popup_menu(menu, anchor.to_owned(), move |s: &mut State, pick, _| {
            if let Some(role) = pick.and_then(|p| p.parse::<RoleId>().ok()) {
                s.bulk_set_role(role, granted);
            }
        });
    }

    /// Gives (or takes) `role` to everyone selected, one `SetMemberRole` each, skipping those
    /// who already have (or lack) it.
    pub fn bulk_set_role(&mut self, role: RoleId, granted: bool) {
        for (uid, roles) in self.selected_members() {
            if roles.contains(&role) != granted {
                self.set_member_role(&uid, role, granted);
            }
        }
    }

    /// Someone's menu by identity, online or not: a member row's ⋮ in settings, or a right-click
    /// on someone offline. Their roles, copy UID, and time out, kick or ban.
    pub fn member_menu(&mut self, uid: String, anchor: impl Into<PopupAnchor>, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let Some(member) = server.members.iter().flatten().find(|m| m.uid == uid) else { return };
        let mut menu = PopupMenu::new().item(
            PopupItem::new("since", format!("Member since {}", crate::ui::date(member.first_seen))).enabled(false),
        );
        if let Some(roles) = role_menu(server, &uid, &member.roles) {
            menu = menu.separator().submenu("Roles", roles);
        }
        menu = menu.separator().item(PopupItem::new("copy-uid", "Copy identity UID"));
        let moderate = server.moderation_items(&uid, &member.nickname);
        if !moderate.is_empty() {
            menu = menu.separator().items(moderate);
        }
        if server.new_owner(&uid).is_some() {
            menu =
                menu.separator().item(PopupItem::new(crate::owner::TRANSFER, "Transfer ownership…").destructive(true));
        }
        tx.popup_menu(menu, anchor, move |s: &mut State, pick, tx| match pick {
            Some("copy-uid") => tx.copy(uid.clone()),
            Some(crate::owner::TRANSFER) => s.confirm_transfer(&uid),
            Some(pick) if crate::bans::Action::picked(pick).is_some() => s.moderation_pick(pick, &uid, tx),
            Some(other) => {
                if let Some((id, granted)) = parse_role_pick(other) {
                    s.set_member_role(&uid, id, granted);
                }
            }
            _ => {}
        });
    }

    // -----------------------------------------------------------------------------------------
    // Prune

    /// Opens the prune dialog with its defaults and asks how many it would remove.
    pub fn open_prune(&mut self) {
        self.open_channel_dialog(crate::channel_admin::DialogKind::Prune);
        self.channel_dialog.prune = PruneOptions { days: 30, include_roles: false };
        self.request_prune_count();
    }

    pub fn set_prune_options(&mut self, options: PruneOptions) {
        if self.channel_dialog.prune != options {
            self.channel_dialog.prune = options;
            self.request_prune_count();
        }
    }

    /// A dry run for the dialog's current options. Its answer is matched up in order. Offline it
    /// waits for the connection, which asks for it.
    fn request_prune_count(&mut self) {
        let options = self.channel_dialog.prune;
        let Some(server) = self.current_mut().filter(|s| s.status == Status::Online) else { return };
        server.prune_queue.push_back(options);
        let PruneOptions { days, include_roles } = options;
        self.admin(AdminAction::PruneMembers { days, include_roles, dry_run: true });
    }

    /// Asks the server to check for a newer version of itself, or with `install`, to update and
    /// restart.
    pub fn server_update(&mut self, install: bool) {
        let Some(server) = self.current_mut() else { return };
        server.server_update = Some(None);
        self.admin(AdminAction::ServerUpdate { install });
    }

    pub fn dismiss_members_notice(&mut self) {
        if let Some(server) = self.current_mut() {
            server.members_notice = None;
        }
    }

    /// The count for the dialog's current options, if it's arrived.
    pub fn prune_count(&self) -> Option<u32> {
        let server = self.current()?;
        server.prune_count.filter(|(o, _)| *o == self.channel_dialog.prune).map(|(_, n)| n)
    }

    // -----------------------------------------------------------------------------------------
    // Messages

    pub fn delete_message(&mut self, channel: ChannelId, message: MessageId) {
        self.send(ClientMsg::DeleteMessage { channel, message });
    }

    /// Right-click on a chat message: react to it, copy it, pin it if you may, edit it if it's
    /// yours, and delete it if it's yours or you may.
    pub fn message_menu(&mut self, channel: ChannelId, message: MessageId, at: PointerPress, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let Some(m) = server.messages.get(&channel).and_then(|l| l.iter().find(|m| m.id == message)) else { return };
        // The server's emoji as `:name:`, which pastes back in as the same emoji.
        // Links to channels are their names, for the same reason.
        let body = server.links().readable(&m.body);
        let body = fireside_proto::emoji::untag(&body, crate::ui::custom_emoji::current(self));
        let uid = m.author_uid.clone();
        let pin = m.pinned.is_none();
        let mut menu = PopupMenu::new();
        let react = server.can_react(channel);
        let reply = server.status == Status::Online
            && server.can_in(channel, Permissions::SEND_MESSAGES)
            && server.supports(crate::replies::SINCE);
        if react {
            menu = menu.item(PopupItem::new("react", "Add reaction"));
        }
        if reply {
            menu = menu.item(PopupItem::new("reply", "Reply"));
        }
        if react || reply {
            menu = menu.separator();
        }
        menu = menu.item(PopupItem::new("copy", "Copy text"));
        let link = self.message_link(channel, message);
        if link.is_some() {
            menu = menu.item(PopupItem::new("copy-link", "Copy message link"));
        }
        menu = menu.item(PopupItem::new("copy-uid", "Copy author UID"));
        let can_edit = server.can_edit(m) && !self.is_editing(channel, message);
        let can_pin = server.can_pin(channel);
        if can_edit || can_pin || server.can_delete(m) {
            menu = menu.separator();
        }
        if can_pin {
            let pinned = m.pinned.is_some();
            menu = menu.item(PopupItem::new("pin", if pinned { "Unpin message" } else { "Pin message" }));
        }
        if can_edit {
            menu = menu.item(PopupItem::new("edit", "Edit message"));
        }
        if server.can_delete(m) {
            menu = menu.item(PopupItem::new("delete", "Delete message").destructive(true));
        }
        tx.popup_menu(menu, at, move |s: &mut State, pick, tx| match pick {
            Some("react") => s.open_reaction_picker(channel, message, crate::reactions::button_key(message), tx),
            Some("reply") => s.reply_to(channel, message, tx),
            Some("copy") => tx.copy(body.clone()),
            Some("copy-link") => tx.copy(link.clone().unwrap_or_default()),
            Some("copy-uid") => tx.copy(uid.clone()),
            Some("pin") => s.set_pinned(channel, message, pin),
            Some("edit") => s.start_editing(channel, message, tx),
            // Rune doesn't promise modifier state for a native menu pick; when it has Shift, use it.
            Some("delete") => s.request_delete_message(channel, message, tx.mods().shift),
            _ => {}
        });
    }

    /// The delete control on a message: asks first, unless Shift is held.
    pub fn request_delete_message(&mut self, channel: ChannelId, message: MessageId, skip_confirm: bool) {
        if skip_confirm {
            self.delete_message(channel, message);
        } else {
            self.open_channel_dialog(crate::channel_admin::DialogKind::DeleteMessage(channel, message));
        }
    }

    /// The pointer moved onto (`inside`) or off a message row, for its hover actions.
    pub fn hover_message(&mut self, message: MessageId, inside: bool) {
        if inside {
            self.hovered_message = Some(message);
        } else if self.hovered_message == Some(message) {
            self.hovered_message = None;
        }
    }

    // -----------------------------------------------------------------------------------------
    // Roles

    pub(crate) fn role_form(&mut self) -> Option<&mut RoleEditor> {
        self.server_form.as_mut().and_then(|f| f.role.as_mut())
    }

    /// The role editor, for text field bindings. Always present while the Roles tab shows it.
    pub fn role_mut(&mut self) -> &mut RoleEditor {
        self.form_mut().role.get_or_insert_with(|| {
            RoleEditor::of(&Role {
                id: EVERYONE_ROLE,
                name: fireside_proto::EVERYONE_NAME.into(),
                color: None,
                permissions: Permissions::NONE,
                position: 0,
                hoist: false,
                mentionable: false,
                icon: None,
                color_end: None,
            })
        })
    }

    pub fn select_role(&mut self, id: RoleId) {
        let Some(editor) = self.current().and_then(|s| Some(s.edit_role(s.role(id)?))) else { return };
        if let Some(form) = &mut self.server_form {
            form.role = Some(editor);
        }
    }

    pub fn create_role(&mut self) {
        let Some(server) = self.current() else { return };
        let known = server.roles.iter().map(|r| r.id).collect();
        if let Some(form) = &mut self.server_form {
            form.creating_role = Some(known);
        }
        self.admin(AdminAction::CreateRole {
            name: "new role".into(),
            color: None,
            permissions: Permissions::NONE,
            hoist: false,
            mentionable: false,
        });
    }

    /// Flips one permission on the role being edited.
    pub fn toggle_role_permission(&mut self, p: Permissions) {
        if self.current().is_none_or(|s| s.unsupported_permissions().has(p)) {
            return;
        }
        if let Some(r) = self.role_form() {
            r.permissions = if r.permissions.has(p) { r.permissions.difference(p) } else { r.permissions | p };
        }
    }

    pub fn toggle_role_mentionable(&mut self) {
        if let Some(r) = self.role_form() {
            r.mentionable = !r.mentionable;
        }
    }

    pub fn toggle_role_hoist(&mut self) {
        if let Some(r) = self.role_form() {
            r.hoist = !r.hoist;
        }
    }

    /// The one colour, or a gradient's first. `None` goes back to the default, from a gradient too.
    pub fn set_role_color(&mut self, color: Option<RoleColor>) {
        if let Some(r) = self.role_form() {
            r.color = color_field(color);
            if color.is_none() {
                r.color_end = None;
            }
        }
    }

    /// A gradient's second colour. `None` goes back to the first alone.
    pub fn set_role_color_end(&mut self, color: Option<RoleColor>) {
        if let Some(r) = self.role_form() {
            r.color_end = color.map(|c| color_field(Some(c)));
        }
    }

    pub fn reset_role(&mut self) {
        if let Some(r) = self.role_form() {
            *r = RoleEditor::of(&r.base);
        }
    }

    pub fn save_role(&mut self) {
        let Some(r) = self.server_form.as_ref().and_then(|f| f.role.as_ref()) else { return };
        let Some(server) = self.current() else { return };
        // One at a time: with two on their way, there's no telling which edits a refusal is about.
        if server.role_save.is_some() || server.refuses(r).is_some() {
            return;
        }
        let unsupported = server.unsupported_permissions();
        let Some(look) = r.name_color() else {
            self.error = Some("Role colours look like #E8B04B. Leave it blank for none.".into());
            return;
        };
        let (color, color_end) = (look.map(NameColor::first), look.and_then(NameColor::end));
        let name = if r.base.is_everyone() {
            r.base.name.clone()
        } else {
            match fireside_proto::clean_name(&r.name.text, fireside_proto::MAX_ROLE_NAME_CHARS) {
                Some(name) => name,
                None => {
                    self.error =
                        Some(format!("Role names are 1 to {} characters.", fireside_proto::MAX_ROLE_NAME_CHARS));
                    return;
                }
            }
        };
        let action = AdminAction::UpdateRole {
            role: r.id,
            name: name.clone(),
            color,
            permissions: r.permissions.difference(unsupported),
            hoist: r.hoist,
            mentionable: r.mentionable,
            icon: r.icon,
            color_end,
        };
        // Shown as saved until it's over (see `RoleEditor::follow`).
        let before = r.base.clone();
        let sent = Role {
            name,
            color,
            permissions: r.permissions,
            hoist: r.hoist,
            mentionable: r.mentionable,
            icon: r.icon,
            color_end,
            ..before.clone()
        };
        let save = RoleSave::new(sent.clone(), before, server);
        if let Some(r) = self.role_form() {
            *r = RoleEditor::of(&sent);
        }
        let end = save.end.clone();
        if let Some(server) = self.current_mut() {
            server.role_save = Some(save);
        }
        self.admin(action);
        if let Some(uid) = end {
            self.send(ClientMsg::FetchUser { uid });
        }
    }

    /// Asks before deleting, in the same dialog as channel deletes.
    pub fn confirm_delete_role(&mut self, id: RoleId) {
        if id != EVERYONE_ROLE {
            self.open_channel_dialog(crate::channel_admin::DialogKind::DeleteRole(id));
        }
    }

    /// Swaps a role with its neighbour above (`up`) or below. Never past `@everyone`.
    pub fn move_role(&mut self, id: RoleId, up: bool) {
        let Some(server) = self.current() else { return };
        let roles: Vec<&Role> = server.sorted_roles().into_iter().filter(|r| !r.is_everyone()).collect();
        let Some(i) = roles.iter().position(|r| r.id == id) else { return };
        let neighbour = if up { i.checked_sub(1).and_then(|i| roles.get(i)) } else { roles.get(i + 1) };
        if let Some(n) = neighbour {
            self.admin(AdminAction::MoveRole { role: id, position: n.position });
        }
    }

    // -----------------------------------------------------------------------------------------
    // Core events

    pub fn apply(&mut self, event: Event) {
        match event {
            Event::Identity(me) => {
                if !matches!(self.page, Page::UserSettings(_)) {
                    self.nick_input = TextEdit::new(&me.nickname);
                }
                let switched = self.me.uid != me.uid;
                self.me = me;
                if switched {
                    self.load_notifications();
                    self.load_recovery();
                    // The old identity's connections are closing. Anything still arriving on them
                    // isn't for the new one.
                    for server in &mut self.servers {
                        server.session = None;
                        server.voice_asked = None;
                    }
                }
            }
            Event::ProfileRead { avatar, profile } => {
                // A form filled in without it would replace it.
                if !profile.is_empty() {
                    self.profile_form = crate::profile::ProfileForm::new(&profile);
                }
                (self.me.avatar, self.me.profile) = (avatar, profile);
            }
            Event::SavedIdentities(_)
            | Event::IdentitySwitched
            | Event::IdentityAdded(_)
            | Event::IdentityRaised(_)
            | Event::IdentityDeleted(_) => self.apply_identities(event),
            Event::Server { server, event } => {
                let Some(index) = self.servers.iter().position(|s| s.bookmark.id == server) else { return };
                // Both only come while you're signed in, so these are from a connection that's
                // closing after you switched identity. They were for the old one.
                if self.servers[index].session.is_none()
                    && matches!(event, ServerEvent::Message(_) | ServerEvent::Speaking { .. })
                {
                    return;
                }
                self.note_known_user(server, &event);
                self.note_gif_offer(server, &event);
                let scan = crate::ui::embeds::scan_for(&event);
                let files = Self::attach_scan(&event);
                self.slow_mode_event(index, &event);
                self.integrations_event(index, &event);
                self.attach_event(index, &event);
                self.sign_in_event(index, &event);
                let talking_to = self.talking_to();
                self.apply_server(index, event);
                self.chat_taken(talking_to);
                self.scan_link_images(index, scan);
                if let Some(connected) = files {
                    self.attach_after(server, connected);
                }
                self.drop_stale_reaction_picker();
            }
            Event::Update(event) => self.update = Some(event),
            Event::Improve(ImproveEvent::Progress { target, tried, rate, expected_secs, .. }) => {
                self.improve =
                    Some(ImproveStatus { running: true, target, tried, rate, expected_secs, finished: None });
            }
            Event::Improve(ImproveEvent::Finished { reached, .. }) => {
                if let Some(status) = &mut self.improve {
                    status.running = false;
                    status.finished = Some(reached);
                }
            }
            Event::ImageReady { hash, bytes } => {
                if let Some(cache) = &self.image_cache {
                    self.images.load(cache, hash, bytes);
                }
            }
            Event::Error(message) => self.show_error(message),
            Event::AudioError(message) => {
                if !self.playing_failed(&message) {
                    self.show_error(message);
                }
            }
            Event::LocalSpeaking(speaking) => self.local_speaking = speaking,
            Event::InputLevel { db, raw_db } => self.mic_level(db, raw_db),
            Event::MicError(why) => self.mic_failed(why),
            Event::StrongSuppressionStopped { too_slow } => self.strong_suppression_stopped(too_slow),
            Event::AudioDevices { inputs, outputs } => self.audio_devices = Some((inputs, outputs)),
            Event::VoiceStats(stats) => {
                if self.page == Page::CallStats {
                    self.call_stats.push(stats);
                }
            }
            Event::LinkImage { url, result } => self.link_image_ready(url, result),
            Event::Gifs { seq, result, .. } => self.gifs_ready(seq, result),
            #[cfg(not(target_arch = "wasm32"))]
            event @ (Event::ScreenSources(_)
            | Event::ScreenThumbnail { .. }
            | Event::Sharing(_)
            | Event::Cameras(_)
            | Event::CameraPreviewStarted { .. }
            | Event::CameraPreviewFailed { .. }
            | Event::VideoEnded { .. }) => self.apply_video(event),
            event @ Event::WatchStats { .. } => self.apply_video(event),
            #[cfg(target_arch = "wasm32")]
            event @ Event::WatchFailed { .. } => self.apply_video(event),
            Event::Dm(event) => self.apply_dm(event),
            Event::File(event) => self.apply_file(event),
            Event::VoiceMessage(event) => self.apply_voice_message(event),
        }
    }

    fn apply_server(&mut self, index: usize, event: ServerEvent) {
        let id = self.servers[index].bookmark.id;
        let call_chat = (self.selected == Some(index) && self.call_chat_open())
            .then(|| self.servers[index].my_voice_channel())
            .flatten();
        // For the taskbar. Taken first: what follows may already change it.
        let mentions = self.servers[index].ping_total();
        match &event {
            ServerEvent::Message(msg) => {
                self.apply_video_message(id, msg);
                self.replies_saw(index, msg);
                self.search_saw(index, msg);
                self.reads_saw(index, msg);
                self.mentions_saw(index, msg);
                self.servers[index].pins_saw(msg);
            }
            ServerEvent::Connected { .. } | ServerEvent::Disconnected { .. } => {
                self.video_disconnected(id);
                self.replies_reset(id);
                self.search_reset(id);
                self.mentions_reset(id);
                if let ServerEvent::Connected { channels, .. } = &event {
                    self.search_channels(id, channels);
                }
            }
            _ => {}
        }
        // An edit can change what a spoiler hides, so hide it again.
        if let ServerEvent::Message(ServerMsg::MessageEdited(m)) = &event {
            self.chat.revealed.retain(|&(server, message, _)| (server, message) != (id, m.id));
        }
        let mut save = false;
        let mut fetch = false;
        // Ask for everyone, online or not, for the member list's offline section.
        let mut fetch_members = false;
        let mut roles_changed = false;
        // A role asked for before this won't be made any more.
        let mut answered = false;
        // The role save that was on its way, now it's over (see `RoleSave`).
        let mut save_over = None;
        let mut owner_told = false;
        let mut refused = None;
        // Members gone from the list (pruned or banned), to drop from the selection too.
        let mut removed: Vec<String> = Vec::new();
        let mut learned = false;
        // For what mentions you by role.
        let my_roles = self.servers[index].me().map(|me| me.roles.clone());
        // A message arrived in the channel in front of you; true if others there were unread.
        let mut arrived: Option<bool> = None;
        // What's on screen may have been read: its messages arrived, or how far you'd read them.
        let read = matches!(&event, ServerEvent::Message(ServerMsg::History { .. } | ServerMsg::ReadState(_)));
        let mut mentioned: Option<TextMessage> = None;
        // You were kicked or banned; true if it just happened, not from an earlier ban.
        let mut removal: Option<(crate::bans::Removed, bool)> = None;
        let mut more_bans = None;
        let mut more_timeouts = None;
        // Your own timeout started, changed or ended; true if you were in one before.
        let mut own_timeout = None;
        let mut connected = false;
        let mut channels_changed = false;
        // The channel in front of you, where mentions don't need to wait for you.
        let watching =
            (self.selected == Some(index) && self.page == Page::Server && self.window_focused && self.chat_visible())
                .then(|| self.servers[index].text_channel)
                .flatten()
                .filter(|c| !self.servers[index].detached.contains_key(c));
        // Decided apart from the counts, which are the same whatever's muted.
        let alert = match &event {
            ServerEvent::Message(ServerMsg::Text(m)) if watching != Some(m.channel) => self.should_alert(index, m),
            _ => false,
        };
        // The channel the composer writes to, in case this update takes it away.
        let had_files = self.channel_spot().is_some_and(|spot| !self.attach.drafts(&spot).is_empty());
        let composing = (self.selected == Some(index))
            .then(|| self.servers[index].text_channel)
            .flatten()
            .map(|id| (id, self.servers[index].channel(id).map(voice_chat::name)));
        {
            let s = &mut self.servers[index];
            if let ServerEvent::Message(msg) = &event {
                more_bans = s.bans.saw(msg);
                s.audit.saw(msg);
                if let Some(review) = s.automod.saw(msg)
                    && review.outcome == HeldOutcome::Declined
                    && s.is_my_uid(&review.author_uid)
                {
                    let place = s.channel(review.channel).map(voice_chat::name).unwrap_or_default();
                    s.notice = Some(format!("A moderator declined your message in {place}."));
                }
                own_timeout = matches!(msg, ServerMsg::TimedOut(_)).then(|| s.timed_out());
                more_timeouts = s.timeouts.saw(msg);
            }
            match event {
                ServerEvent::Connecting => s.status = Status::Connecting,
                ServerEvent::Connected { version, session, info, roles, channels, users, categories } => {
                    if s.bookmark.name != info.name {
                        s.bookmark.name = info.name.clone();
                        save = true;
                    }
                    s.status = Status::Online;
                    s.pending_key = None;
                    s.removed = None;
                    s.bans = Default::default();
                    s.audit = Default::default();
                    s.automod = Default::default();
                    s.timeouts = Default::default();
                    s.protocol = version;
                    s.retry.connected();
                    s.session = Some(session);
                    s.info = Some(info);
                    s.number_old_emoji();
                    s.reads.connected(&channels, s.supports(fireside_proto::VOICE_CHAT_SINCE));
                    connected = true;
                    s.users = users;
                    s.roles = roles;
                    // The server says who it is next, if anyone.
                    s.owner = None;
                    s.messages.clear();
                    s.detached.clear();
                    s.pins.clear();
                    s.speaking.clear();
                    s.typing.clear();
                    s.channels = channels;
                    s.open_voice = None;
                    s.categories = categories;
                    s.fix_text_channel();
                    s.notice = None;
                    s.server_update = None;
                    s.prune_queue.clear();
                    s.prune_count = None;
                    // Anything may have changed while you were away, if only by the server updating.
                    roles_changed = true;
                    answered = true;
                    save_over = s.role_save.take();
                    fetch = true;
                    fetch_members = s.supports(MEMBER_LIST_VERSION);
                }
                ServerEvent::FingerprintLearned(fp) => {
                    s.bookmark.fingerprint = Some(fp);
                    save = true;
                    learned = true;
                }
                ServerEvent::Speaking { session, speaking } => {
                    if speaking {
                        s.speaking.insert(session);
                    } else {
                        s.speaking.remove(&session);
                    }
                }
                ServerEvent::Message(msg) => match msg {
                    ServerMsg::UserJoined(user) => {
                        s.merge_member(&user.uid, &user.nickname, user.avatar, &user.roles, user.first_seen);
                        s.users.retain(|u| u.session != user.session);
                        s.users.push(user);
                    }
                    ServerMsg::UserLeft { session } => {
                        // Leaving is when they were last seen.
                        if let Some(uid) = s.user(session).map(|u| u.uid.clone())
                            && let Some(m) = s.members.iter_mut().flatten().find(|m| m.uid == uid)
                        {
                            m.last_seen = unix_now();
                        }
                        s.users.retain(|u| u.session != session);
                        s.speaking.remove(&session);
                        s.typing.left(session);
                    }
                    ServerMsg::UserUpdated(user) => {
                        if user.voice_channel.is_none() || user.voice.silenced() {
                            s.speaking.remove(&user.session);
                        }
                        // Back in voice here: the note about the other device is out of date.
                        if s.session == Some(user.session)
                            && user.voice_channel.is_some()
                            && s.notice.as_deref() == Some(VOICE_MOVED_NOTICE)
                        {
                            s.notice = None;
                        }
                        s.merge_member(&user.uid, &user.nickname, user.avatar, &user.roles, user.first_seen);
                        if let Some(u) = s.users.iter_mut().find(|u| u.session == user.session) {
                            *u = user;
                        }
                    }
                    ServerMsg::ServerUpdated(info) => {
                        if s.bookmark.name != info.name {
                            s.bookmark.name = info.name.clone();
                            save = true;
                        }
                        // Saving the open form mustn't put back an icon that was just changed elsewhere.
                        if let Some(form) = self.server_form.as_mut().filter(|f| f.server == s.bookmark.id)
                            && s.info.as_ref().is_some_and(|old| old.icon == form.icon)
                        {
                            form.icon = info.icon;
                        }
                        s.info = Some(info);
                        s.number_old_emoji();
                    }
                    ServerMsg::CategoriesUpdated(categories) => {
                        s.collapsed.retain(|id| categories.iter().any(|c| c.id == *id));
                        s.categories = categories;
                        s.fix_text_channel();
                    }
                    ServerMsg::ChannelsUpdated(channels) => {
                        s.channels = channels;
                        let channels = &s.channels;
                        s.messages.retain(|id, _| channels.iter().any(|c| c.id == *id));
                        s.detached.retain(|id, _| channels.iter().any(|c| c.id == *id));
                        s.pins.retain(|id, _| channels.iter().any(|c| c.id == *id));
                        s.fix_text_channel();
                        channels_changed = true;
                        fetch = true;
                    }
                    ServerMsg::Text(message) => {
                        s.typing.posted(message.channel, &message.author_uid, &s.users);
                        if message.mass == Some(MassMention::Here) {
                            s.here_live.insert(message.id);
                        }
                        let mention = s.mentions_me(&message);
                        if watching == Some(message.channel) {
                            arrived = Some(s.reads.first_unread(message.channel).is_some_and(|id| id < message.id));
                        }
                        // Counted even for channels whose history isn't loaded yet.
                        if s.me().is_some_and(|me| me.uid != message.author_uid) {
                            s.reads.arrived(message.channel, message.id, mention);
                        }
                        if mention {
                            mentioned = Some(message.clone());
                        }
                        s.take_message(message);
                    }
                    ServerMsg::History { channel, messages } => {
                        s.messages.insert(channel, messages);
                    }
                    ServerMsg::MessageDeleted { channel, message } => {
                        if let Some(list) = s.messages.get_mut(&channel) {
                            list.retain(|m| m.id != message);
                        }
                    }
                    ServerMsg::MessageEdited(mut message) => {
                        let edited = s
                            .messages
                            .get_mut(&message.channel)
                            .and_then(|l| l.iter_mut().find(|m| m.id == message.id));
                        if let Some(m) = edited {
                            // An edit comes without reactions; they're as they were.
                            message.reactions = std::mem::take(&mut m.reactions);
                            *m = message;
                        }
                    }
                    ServerMsg::Reacted { channel, message, emoji, uid, added } => {
                        s.apply_reaction(channel, message, &emoji, &uid, added)
                    }
                    ServerMsg::Members(list) => s.members = Some(list),
                    ServerMsg::ScheduledTexts(list) => s.scheduled = list,
                    ServerMsg::MembersRemoved { uids } => {
                        s.remove_members(&uids);
                        removed.extend(uids);
                    }
                    ServerMsg::PruneResult { count, dry_run: true } => {
                        if let Some(options) = s.prune_queue.pop_front() {
                            s.prune_count = Some((options, count));
                        }
                    }
                    ServerMsg::PruneResult { count, dry_run: false } => {
                        s.prune_count = None;
                        s.members_notice =
                            Some(format!("Pruned {count} {}.", if count == 1 { "member" } else { "members" }));
                    }
                    ServerMsg::MemberUpdated(member) => {
                        if member.banned {
                            s.remove_members(std::slice::from_ref(&member.uid));
                            removed.push(member.uid);
                        } else {
                            s.merge_member(
                                &member.uid,
                                &member.nickname,
                                member.avatar,
                                &member.roles,
                                member.first_seen,
                            );
                            if let Some(m) = s.members.iter_mut().flatten().find(|m| m.uid == member.uid) {
                                m.last_seen = member.last_seen;
                                m.security_level = member.security_level;
                                m.joined_via = member.joined_via.clone();
                            }
                            // Online copies follow too, in case `UserUpdated` is still on its way.
                            for u in s.users.iter_mut().filter(|u| u.uid == member.uid) {
                                u.roles = member.roles.clone();
                            }
                        }
                    }
                    ServerMsg::RolesUpdated(roles) => {
                        // A deleted role leaves members without a separate update.
                        let known = |id: &RoleId| roles.iter().any(|r| r.id == *id);
                        for u in &mut s.users {
                            u.roles.retain(known);
                        }
                        for m in s.members.iter_mut().flatten() {
                            m.roles.retain(known);
                        }
                        // Nothing's left to save.
                        s.role_save.take_if(|save| !known(&save.sent.id));
                        s.roles = roles;
                        roles_changed = true;
                    }
                    ServerMsg::ServerOwner { uid } => {
                        s.owner = uid;
                        owner_told = true;
                    }
                    ServerMsg::Kicked { reason, banned } => {
                        removal = Some((crate::bans::Removed::new(banned, &reason), true));
                    }
                    // The update taking you out of voice follows; the audio side already knows.
                    ServerMsg::VoiceMovedElsewhere { .. } => {
                        s.notice = Some(VOICE_MOVED_NOTICE.to_owned());
                    }
                    ServerMsg::ServerUpdate(state) => s.server_update = Some(Some(state)),
                    ServerMsg::Error { message } => {
                        // A refused update request isn't waiting for an answer any more.
                        if s.server_update == Some(None) {
                            s.server_update = None;
                        }
                        // Nor is a dry run, once you may not prune any more.
                        if !s.can(Permissions::PRUNE_MEMBERS) {
                            s.prune_queue.clear();
                        }
                        refused = Some(message);
                        answered = true;
                    }
                    ServerMsg::UserUnknown { uid } => {
                        s.voice_asked.take_if(|asked| asked.end == uid);
                        save_over = s.role_save.take_if(|save| save.end.as_ref() == Some(&uid));
                    }
                    ServerMsg::RoleUpdateDone { role } => {
                        save_over = s.role_save.take_if(|save| save.sent.id == role);
                    }
                    // Not your own typing, from this device or another.
                    ServerMsg::Typing { channel, session }
                        if s.session != Some(session) && !s.user(session).is_some_and(|u| s.is_me(u)) =>
                    {
                        s.typing.started(channel, session, crate::slow_mode::now_ms());
                    }
                    _ => {}
                },
                ServerEvent::Rejected(RejectReason::Banned { reason }) => {
                    removal = Some((crate::bans::Removed::new(true, &reason), false));
                }
                // `sign_in_event` has seen to these.
                ServerEvent::SignInReady { .. } | ServerEvent::SignInBack(_) => {}
                ServerEvent::Rejected(reason) => {
                    // A full server may have room later; the other refusals won't change.
                    if reason != RejectReason::ServerFull {
                        s.retry.give_up();
                    }
                    s.status = Status::Failed(reason.to_string());
                }
                ServerEvent::Disconnected { reason } => {
                    s.retry.ended(&reason, crate::slow_mode::now_ms());
                    if !matches!(s.status, Status::Failed(_)) {
                        s.status = if reason == "disconnected" { Status::Offline } else { Status::Failed(reason) };
                    }
                    s.session = None;
                    s.voice_asked = None;
                    s.users.clear();
                    s.pins.clear();
                    s.scheduled.clear();
                    s.speaking.clear();
                    s.typing.clear();
                    s.members = None;
                    s.prune_queue.clear();
                    s.prune_count = None;
                }
            }
        }
        let cleared = (connected || channels_changed) && self.forget_lost_drafts(index);
        if let Some((id, name)) = composing
            && self.servers[index].text_channel != Some(id)
        {
            self.text_channel_lost(index, name.as_deref(), had_files);
        }
        if cleared {
            self.servers[index].say_draft_cleared();
        }
        // Moved to another call with the chat beside it: that call's chat now.
        if let Some(now) = self.servers[index].my_voice_channel()
            && call_chat.is_some_and(|before| before != now)
        {
            self.select_text_channel(now);
        }
        if let Some((removed, live)) = removal {
            self.was_removed(index, removed, live);
        }
        if more_bans.is_some() {
            self.fetch_bans(index, more_bans);
        }
        self.sync_bans(index);
        self.sync_audit(index);
        self.sync_words(index);
        // Who sees which channels comes again after every change to roles, too. And someone who's timed
        // out hears of only their own meanwhile.
        if connected || channels_changed || own_timeout.is_some() {
            self.fetch_held(index);
        }
        if let Some(was) = own_timeout {
            self.own_timeout_changed(index, was);
        }
        if more_timeouts.is_some() {
            self.fetch_timeouts(index, more_timeouts);
        }
        self.sync_timeouts(index);
        if save {
            self.save_bookmarks();
        }
        let roles_moved = !connected && self.servers[index].me().is_some_and(|me| Some(&me.roles) != my_roles.as_ref());
        if roles_moved {
            self.servers[index].reads.recount();
        }
        if channels_changed {
            self.relabel_found(index);
        }
        if connected || channels_changed || roles_moved {
            self.mentions_changed(index);
        }
        // Before the history, so where the unread messages begin is known when that arrives.
        self.sync_reads(index, connected);
        if let Some(message) = mentioned {
            self.mentioned(index, &message);
        }
        if self.selected == Some(index) {
            if read {
                self.mark_read();
            } else if let Some(line) = arrived {
                self.read_arrival(line);
            }
        }
        if fetch && self.selected == Some(index) {
            self.request_history();
            self.request_pins();
            // The channel on screen may have changed under you.
            self.mark_read();
        }
        if connected && self.selected == Some(index) && self.channel_dialog.open == Some((id, DialogKind::Prune)) {
            self.request_prune_count();
        }
        // After the history: answers come in the order they're asked for, and this one can be long.
        if fetch_members {
            self.command(Command::Send { server: id, msg: ClientMsg::FetchMembers });
        }
        if self.selected == Some(index) {
            self.settle_draft();
        }
        if roles_changed || answered || save_over.is_some() {
            self.refresh_role_form(index, answered, save_over);
        }
        self.close_lost_transfer(index);
        if owner_told {
            self.owner_changed(index);
        }
        if let Some(message) = refused {
            // Beside what was refused: the settings page covers the chat, where it'd go unseen.
            match self.settings_form(index) {
                Some(form) => form.notice = Some(message),
                None => self.servers[index].notice = Some(message),
            }
        }
        if !removed.is_empty()
            && let Some(form) = self.server_form.as_mut().filter(|f| f.server == self.servers[index].bookmark.id)
        {
            form.member_selection.retain(|uid| !removed.contains(uid));
        }
        if learned {
            self.notify_learned(index);
        }
        if alert {
            self.alert(index);
        }
        if self.servers[index].ping_total() != mentions {
            self.sync_taskbar();
        }
    }

    /// The server settings form, if `index`'s settings are on screen.
    pub fn settings_form(&mut self, index: usize) -> Option<&mut ServerForm> {
        let id = self.servers[index].bookmark.id;
        let shown = self.selected == Some(index) && matches!(self.page, Page::ServerSettings(_));
        self.server_form.as_mut().filter(|f| shown && f.server == id)
    }

    /// After a role list update: select a role we just created, follow the edited role's new
    /// values where there are no unsaved edits, and drop it if it was deleted. `answered` if a role
    /// that was asked for won't come any more; `save_over` is the save that just ended, if one did.
    fn refresh_role_form(&mut self, index: usize, answered: bool, save_over: Option<RoleSave>) {
        let server = &self.servers[index];
        let Some(form) = self.server_form.as_mut().filter(|f| f.server == server.bookmark.id) else { return };
        if answered {
            // A new role from here on is someone else's.
            form.creating_role = None;
        }
        if let Some(known) = &form.creating_role
            && let Some(new) = server.sorted_roles().into_iter().find(|r| !known.contains(&r.id))
        {
            form.role = Some(server.edit_role(new));
            form.creating_role = None;
            return;
        }
        let Some(editor) = &mut form.role else { return };
        match server.role(editor.id) {
            // What comes while a save is on its way waits for it to be over.
            Some(role) if server.role_save.as_ref().is_some_and(|s| s.sent.id == role.id) => {}
            Some(role) => {
                let over = save_over.filter(|s| s.sent.id == role.id);
                editor.follow(role, over, server);
            }
            None => {
                let roles = server.sorted_roles();
                let pick = roles.iter().find(|r| !r.is_everyone() && server.may_edit_role(r)).or(roles.first());
                form.role = pick.map(|r| server.edit_role(r));
            }
        }
    }
}

/// The "Roles" submenu of a person's menu: roles below yours, checked where they have it.
/// `None` when you can't change their roles.
fn role_menu(server: &Server, uid: &str, their_roles: &[RoleId]) -> Option<PopupMenu> {
    let items: Vec<PopupItem> = server
        .assignable_roles(uid, their_roles)
        .into_iter()
        .map(|r| {
            let has = their_roles.contains(&r.id);
            PopupItem::new(format!("role-{}-{}", r.id, if has { "take" } else { "give" }), r.name.clone()).checked(has)
        })
        .collect();
    (!items.is_empty()).then(|| PopupMenu::new().items(items))
}

/// Seconds since the Unix epoch, as `Member::last_seen` counts.
pub fn unix_now() -> i64 {
    web_time::SystemTime::now().duration_since(web_time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Reads a `role-<id>-give` / `role-<id>-take` menu pick.
fn parse_role_pick(pick: &str) -> Option<(RoleId, bool)> {
    let rest = pick.strip_prefix("role-")?;
    let (id, what) = rest.rsplit_once('-')?;
    let granted = match what {
        "give" => true,
        "take" => false,
        _ => return None,
    };
    Some((id.parse().ok()?, granted))
}

/// An invite link or address. In the browser a server is reached through its website, so
/// anything but a `fireside://` link is a site: its host and port are kept as typed (no default
/// port is added), and a pasted URL's scheme and path are dropped.
fn parse_invite(input: &str) -> Result<invite::Invite, String> {
    #[cfg(target_arch = "wasm32")]
    return parse_site(input);
    #[cfg(not(target_arch = "wasm32"))]
    invite::parse(input)
}

/// What the browser takes: a server's website, or an invite link.
#[cfg(any(test, target_arch = "wasm32"))]
fn parse_site(input: &str) -> Result<invite::Invite, String> {
    let input = input.trim();
    let rest = match input.split_once("://") {
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("fireside") => return invite::parse(input),
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http") => rest,
        _ => input,
    };
    invite::not_a_message_link(input)?;
    let address = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if address.is_empty() {
        return Err("enter the server's website address".into());
    }
    Ok(invite::Invite { address: address.to_owned(), fingerprint: None, privilege_key: None })
}

/// Largest side, in pixels, a server icon is scaled down to when it has to be re-encoded to fit
/// [`fireside_proto::MAX_IMAGE_BYTES`]. Avatars go through the cropper (`ui::cropper`) instead.
pub(crate) const ICON_SIDE: u32 = 512;

/// A picked picture as the server takes it, and its hash. One over `max_bytes` (or in a format the
/// protocol doesn't carry) is scaled to fit a `max_side` square and re-encoded; see
/// [`crate::picture`].
fn fit_picked_image(bytes: Vec<u8>, max_bytes: usize, max_side: u32) -> Result<(ImageHash, Vec<u8>), String> {
    let picked = bytes.len();
    let bytes = crate::picture::fit(bytes, max_bytes, max_side)?;
    if bytes.len() != picked {
        tracing::info!("shrank a picked picture from {picked} to {} bytes", bytes.len());
    }
    Ok((fireside_proto::image::validate(&bytes)?, bytes))
}

fn image_dialog(title: &str) -> FileDialogOptions {
    let mut options = FileDialogOptions::new().filter("Images", &["png", "jpg", "jpeg", "webp", "gif"]);
    options.title = title.to_owned();
    options
}

/// A device's name, with its id if others in `devices` are called the same. On Linux most are: each
/// is listed once for every way to open it.
fn device_label(device: &AudioDevice, devices: &[AudioDevice]) -> String {
    let same_name = devices.iter().filter(|d| d.name == device.name).count();
    match &device.id {
        Some(id) if same_name > 1 => format!("{} ({id})", device.name),
        _ => device.name.clone(),
    }
}

/// What `None` means for a device setting.
fn default_device_label(input: bool) -> &'static str {
    if !input && cfg!(windows) { "Default communications device" } else { "Default" }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Scratch, channel, state, summary};

    #[test]
    fn devices_with_the_same_name_show_their_ids() {
        let device = |name: &str, id: &str| AudioDevice { name: name.into(), id: Some(id.into()) };
        let devices = [device("HDMI", "hw:1"), device("Headset", "hw:0"), device("Headset", "plughw:0")];
        let labels = devices.each_ref().map(|d| device_label(d, &devices));
        assert_eq!(labels, ["HDMI", "Headset (hw:0)", "Headset (plughw:0)"]);
    }

    #[test]
    fn a_browser_takes_websites_and_invites_but_not_message_links() {
        for (input, address) in [
            ("chat.example.com", "chat.example.com"),
            (" https://chat.example.com:8443/ ", "chat.example.com:8443"),
            ("HTTP://localhost:7780/app?x=1#y", "localhost:7780"),
            ("fireside://chat.example.com:7710?key=tok", "chat.example.com:7710"),
        ] {
            assert_eq!(parse_site(input).unwrap().address, address);
        }
        for input in [
            "fireside://a.example/message/1/2/?key=tok",
            "FIRESIDE://a.example/message/1/2/",
            "a.example/message/1/2",
            "https://a.example/message/1/2/",
            "fireside:/a.example/message/1/2",
        ] {
            assert!(parse_site(input).is_err(), "{input}");
        }
    }

    #[test]
    fn an_icon_picked_for_one_server_doesnt_land_on_another() {
        let png = crate::sunset_png(40, 40);
        for (then, lands) in [(0, true), (1, false)] {
            let mut s = crate::offline_state();
            crate::demo(&mut s);
            s.open_server_settings(ServerTab::Overview);
            let mut rt = rune::Runtime::new(s, crate::ui::view, (1240.0, 780.0), rune::Env::new(true, 1.0));
            rt.update(|s, tx| s.pick_server_icon(tx));
            rt.update(|s, _| {
                s.select(then);
                s.open_server_settings(ServerTab::Overview);
            });
            rt.frame(0.0);
            let file = rune::FileHandle::from_bytes("icon.png", png.clone());
            rt.resolve_file_dialog_handles(Some(vec![file])).unwrap();
            rt.frame(0.0);
            let icon = rt.state.server_form.as_ref().unwrap().icon;
            assert_eq!(icon == Some(fireside_proto::image::hash(&png)), lands);
        }
    }

    /// Shrinking a photo takes a moment. Saving meanwhile would send the old icon, and look as if it
    /// had sent the new one.
    #[test]
    fn an_icon_is_waited_for_before_anything_is_saved() {
        use crate::test_support::{come_back, with_app};

        let png = crate::sunset_png(40, 40);
        let mut s = crate::offline_state();
        crate::demo(&mut s);
        s.open_server_settings(ServerTab::Overview);
        let (core, mut commands) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        let mut rt = rune::Runtime::new(s, crate::ui::view, (1240.0, 780.0), rune::Env::new(true, 1.0));
        let app = with_app(&mut rt);
        let mut saved = move || {
            std::iter::from_fn(|| commands.try_recv().ok()).find_map(|c| match c {
                Command::Send { msg: ClientMsg::Admin(AdminAction::UpdateServer { icon, .. }), .. } => Some(icon),
                _ => None,
            })
        };
        rt.update(|s, tx| s.pick_server_icon(tx));
        let file = rune::FileHandle::from_bytes("icon.png", png.clone());
        rt.resolve_file_dialog_handles(Some(vec![file])).unwrap();
        rt.frame(0.0);
        // While it's read, and while it's shrunk.
        for _ in 0..2 {
            assert!(rt.state.waiting.is_some());
            rt.click("server/save");
            assert_eq!(saved(), None);
            come_back(&mut rt, &app);
        }
        assert!(rt.state.waiting.is_none());
        rt.click("server/save");
        assert_eq!(saved(), Some(Some(fireside_proto::image::hash(&png))));
    }

    #[test]
    fn the_member_list_toggle_is_saved() {
        let dir = Scratch::new("members-toggle");
        // A settings file from before the toggle existed still shows the list.
        let path = dir.file("settings.toml", b"mention_sound = true\n");
        let settings = Settings::load(&path).unwrap();
        assert!(settings.show_members);
        let mut s = State::new(summary("me"), Vec::new(), settings, None, None, Some(path.clone()));
        s.toggle_members();
        assert!(!s.settings.show_members);
        assert!(!Settings::load(&path).unwrap().show_members);
        s.toggle_members();
        assert!(Settings::load(&path).unwrap().show_members);
    }

    #[test]
    fn a_file_that_couldnt_be_loaded_isnt_saved_over() {
        let dir = Scratch::new("unread-files");
        let (settings, servers) = (dir.0.join("settings.toml"), dir.0.join("servers.toml"));
        let mut s = crate::offline_state();
        s.settings_path = Some(settings.clone());
        s.servers_path = Some(servers.clone());

        // Another program was holding it.
        std::fs::write(&settings, "mention_sound = false\n").unwrap();
        s.couldnt_load("settings", settings.clone(), &LoadError::Unreadable("in use".into()));
        s.toggle_members();
        assert!(s.error.take().unwrap().contains("Couldn't save your settings"));
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), "mention_sound = false\n");

        // A damaged one makes way.
        std::fs::write(&servers, "[[server").unwrap();
        let damaged = store::load_bookmarks(&servers).unwrap_err();
        s.couldnt_load("server list", servers.clone(), &damaged);
        assert!(s.error.take().unwrap().contains("damaged"));
        s.add_startup_invite("one.example:7710");
        assert_eq!(s.error, None);
        assert_eq!(store::load_bookmarks(&servers).unwrap().len(), 1);
        assert_eq!(std::fs::read_to_string(dir.0.join("servers.damaged-1")).unwrap(), "[[server");

        // One that can't be written says so. This is where it would be written first.
        std::fs::create_dir(dir.0.join("servers.tmp")).unwrap();
        s.add_startup_invite("two.example:7710");
        assert!(s.error.take().unwrap().contains("Couldn't save your server list"));
    }

    #[test]
    fn everything_that_went_wrong_at_startup_is_said() {
        let mut s = crate::offline_state();
        for message in ["One.", "Two."] {
            s.apply(Event::Error(message.into()));
        }
        s.apply(Event::SavedIdentities(Vec::new()));
        assert_eq!(s.error.as_deref(), Some("One. Two."));
        s.apply(Event::Error("Three.".into()));
        assert_eq!(s.error.as_deref(), Some("Three."));
    }

    #[test]
    fn a_profile_read_late_takes_the_place_of_what_was_typed() {
        let mut s = crate::offline_state();
        let details = |bio: &str| fireside_proto::UserProfile { bio: bio.into(), ..Default::default() };
        s.profile_form = crate::profile::ProfileForm::new(&details("typed"));
        s.save_profile_details();
        s.apply(Event::ProfileRead { avatar: None, profile: details("real") });
        assert_eq!((s.profile_form.draft().unwrap(), s.me.profile), (details("real"), details("real")));
    }

    #[test]
    fn improve_target_stays_above_a_level_past_40() {
        let mut s = state();
        s.me.security_level = 45;
        s.nudge_target_level(1);
        assert_eq!(s.settings.target_security_level, 47);
        s.nudge_target_level(-1);
        assert_eq!(s.settings.target_security_level, 46);
    }

    #[test]
    fn a_deleted_mention_forgets_who_it_picked() {
        let mut s = state();
        let alex = |uid: &str| Pick::Person { uid: uid.into(), nickname: "Alex".into() };
        // Picks one Alex from the `@` list, deletes the mention, then picks the other.
        s.draft = TextEdit::new("@Al");
        s.draft.set_selection(3, 3);
        s.accept_mention(0, &alex("alex1"));
        s.draft = TextEdit::new("hi @Al");
        s.draft.set_selection(6, 6);
        s.accept_mention(3, &alex("alex2"));
        assert_eq!(s.chosen_pings, [("Alex".to_owned(), Target::Person("alex2".into()))]);
        // Pasting over the whole draft forgets the picks it replaces, even if it names them again.
        s.draft = TextEdit::new("@Alex ");
        s.draft.set_selection(0, 6);
        let paste = KeyEvent { key: Key::Command('v'), mods: rune::Mods { ctrl: true, ..Default::default() } };
        s.forget_replaced_picks(&paste);
        assert!(s.chosen_pings.is_empty());
        s.chosen_pings.push(("Alex".to_owned(), Target::Person("alex2".into())));
        // A second mention keeps the first pick.
        s.draft = TextEdit::new("@Alex and @Al");
        s.draft.set_selection(13, 13);
        s.accept_mention(10, &alex("alex1"));
        assert_eq!(s.chosen_pings.len(), 2);
    }

    #[test]
    fn colours_parse() {
        assert_eq!(parse_color(""), Some(None));
        assert_eq!(parse_color("  "), Some(None));
        assert_eq!(parse_color("#E8B04B"), Some(Some(0xE8B04B)));
        assert_eq!(parse_color("4fa3e8"), Some(Some(0x4FA3E8)));
        assert_eq!(parse_color("#fa0"), Some(Some(0xFFAA00)));
        assert_eq!(parse_color("#12345"), None);
        assert_eq!(parse_color("#GGGGGG"), None);
        assert_eq!(color_hex(0x4FA3E8), "#4FA3E8");
    }

    #[test]
    fn role_picks_parse() {
        assert_eq!(parse_role_pick("role-12-give"), Some((12, true)));
        assert_eq!(parse_role_pick("role-3-take"), Some((3, false)));
        assert_eq!(parse_role_pick("role-3-keep"), None);
        assert_eq!(parse_role_pick("kick"), None);
    }

    fn role(id: RoleId, position: i32, permissions: Permissions) -> Role {
        Role { position, ..crate::test_support::role(id, permissions) }
    }

    fn user(session: SessionId, roles: &[RoleId]) -> UserInfo {
        let uid = format!("uid{session}");
        UserInfo { nickname: format!("u{session}"), roles: roles.to_vec(), ..crate::test_support::user(session, &uid) }
    }

    fn online(roles: Vec<Role>, users: Vec<UserInfo>) -> State {
        let bookmark = Bookmark { id: 1, name: "s".into(), address: "a".into(), fingerprint: None };
        let mut s = State::new(summary("uid1"), vec![bookmark], Settings::default(), None, None, None);
        let info = ServerInfo {
            name: "s".into(),
            motd: String::new(),
            min_security_level: 0,
            icon: None,
            emoji: Vec::new(),
            direct_messages: false,
            sounds: Vec::new(),
            attachments: None,
        };
        let event = ServerEvent::Connected {
            version: fireside_proto::PROTOCOL_VERSION,
            session: 1,
            info,
            roles,
            channels: vec![],
            users,
            categories: vec![],
        };
        s.apply(Event::Server { server: 1, event });
        s
    }

    /// Lists of people come out as they did when each person was looked up on their own.
    #[test]
    fn lists_of_people_match_looking_each_one_up() {
        use std::cmp::Reverse;
        let roles = vec![role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE), role(1, 1, Permissions::NONE)];
        // 60 people, some on two devices, in every status; you're in the middle, and invisible.
        let mut users: Vec<UserInfo> = Vec::new();
        for i in 2..=90 {
            let mut u = user(i, if i % 5 == 0 { &[1] } else { &[] });
            u.uid = format!("uid{}", i % 60);
            u.presence = Presence::ALL[(i % 60) as usize % Presence::ALL.len()];
            u.voice_channel = (i % 7 == 0).then_some(1);
            users.push(u);
        }
        let mut me = user(1, &[]);
        me.presence = Presence::Invisible;
        users.insert(40, me);
        let mut s = online(roles, users);
        s.servers[0].members = Some(
            (0..120)
                .map(|i| Member {
                    uid: format!("uid{i}"),
                    nickname: format!("Name {}", i * 37 % 40),
                    avatar: None,
                    roles: if i % 4 == 0 { vec![1] } else { Vec::new() },
                    first_seen: i,
                    last_seen: 1000 - i % 9,
                    banned: false,
                    security_level: 8,
                    joined_via: JoinMethod::Unknown,
                })
                .collect(),
        );
        let check = |server: &Server| {
            let members = server.members.as_ref().unwrap();
            for m in members {
                let online = server.online_uids().contains(m.uid.as_str());
                assert_eq!(online, server.online(&m.uid), "{}", m.uid);
            }
            let uids = |list: Vec<&Member>| list.iter().map(|m| m.uid.clone()).collect::<Vec<_>>();
            let name = |m: &Member| m.nickname.to_lowercase();
            let mut offline: Vec<&Member> = members.iter().filter(|m| !server.online(&m.uid)).collect();
            offline.sort_by_cached_key(|m| (name(m), m.uid.clone()));
            assert!(!offline.is_empty() && offline.len() < members.len());
            assert_eq!(uids(server.offline_members()), uids(offline));
            for descending in [false, true] {
                let mut activity: Vec<&Member> = members.iter().collect();
                let mut seen = activity.clone();
                activity.sort_by_cached_key(|m| (!server.online(&m.uid), Reverse(server.rank_of(&m.roles)), name(m)));
                seen.sort_by_cached_key(|m| (if server.online(&m.uid) { i64::MAX } else { m.last_seen }, name(m)));
                if descending {
                    activity.reverse();
                    seen.reverse();
                }
                let sorted = |column| uids(server.sorted_members(MemberSort { column, descending }));
                assert_eq!(sorted(MemberColumn::Activity), uids(activity));
                assert_eq!(sorted(MemberColumn::LastSeen), uids(seen));
            }
        };
        check(&s.servers[0]);
        // You're still found when the list moves around you: someone leaves, you change status
        // (which moves you to the end), and after reconnecting as another session.
        let apply = |s: &mut State, msg| s.apply(Event::Server { server: 1, event: ServerEvent::Message(msg) });
        assert_eq!(s.servers[0].me().unwrap().session, 1);
        apply(&mut s, ServerMsg::UserLeft { session: 2 });
        assert_eq!(s.servers[0].me().unwrap().session, 1);
        check(&s.servers[0]);
        let mut me = user(1, &[]);
        me.presence = Presence::Away;
        apply(&mut s, ServerMsg::UserUpdated(me));
        assert_eq!(s.servers[0].me().unwrap().presence, Presence::Away);
        check(&s.servers[0]);
        s.servers[0].session = Some(30);
        assert_eq!(s.servers[0].me().unwrap().session, 30);
        s.servers[0].session = Some(1000);
        assert!(s.servers[0].me().is_none());
        check(&s.servers[0]);
    }

    #[test]
    fn permissions_and_rank_gate_moderation() {
        let roles = vec![
            role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE),
            role(1, 1, Permissions::NONE),
            role(2, 2, Permissions::VOICE_MANAGEMENT | Permissions::KICK_MEMBERS),
            role(3, 3, Permissions::ADMINISTRATOR),
        ];
        let s = online(roles, vec![user(1, &[2]), user(2, &[1]), user(3, &[3])]);
        let server = s.current().unwrap();
        assert!(server.can(Permissions::MUTE_MEMBERS) && server.can(Permissions::KICK_MEMBERS));
        assert!(!server.can(Permissions::BAN_MEMBERS) && !server.can(Permissions::EDIT_SERVER));
        assert!(server.outranks(server.user(2).unwrap()));
        assert!(!server.outranks(server.user(3).unwrap()));
        assert!(!server.outranks(server.user(1).unwrap()), "never yourself");
        assert_eq!(server.default_settings_tab(), ServerTab::Local);
    }

    #[test]
    fn channel_overrides_decide_what_you_can_do_and_losing_every_channel_empties_the_chat() {
        use fireside_proto::{Channel, Overwrite};
        let roles = vec![role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE), role(2, 1, Permissions::NONE)];
        let mut s = online(roles, vec![user(1, &[]), user(2, &[2])]);
        let channel = |id, name, overwrites| Channel { slow_mode_secs: 30, overwrites, ..channel(id, name) };
        let read_only = Overwrite { role: EVERYONE_ROLE, allow: Permissions::NONE, deny: Permissions::SEND_MESSAGES };
        let skip = Overwrite { role: 2, allow: Permissions::BYPASS_SLOW_MODE, deny: Permissions::NONE };
        let channels = vec![channel(1, "news", vec![read_only, skip]), channel(2, "chat", vec![])];
        s.apply(Event::Server { server: 1, event: ServerEvent::Message(ServerMsg::ChannelsUpdated(channels)) });
        let server = s.current().unwrap();
        assert_eq!(server.text_channel, Some(1));
        assert!(!server.can_in(1, Permissions::SEND_MESSAGES) && server.can_in(2, Permissions::SEND_MESSAGES));
        // The bypass is role 2's, in news only; slow mode still applies to us.
        assert!(!server.can_in(1, Permissions::BYPASS_SLOW_MODE));
        assert!(!server.can_in(99, Permissions::VIEW_CHANNELS), "channels we don't have");

        // The server stops sending news: chat is picked instead.
        let only_chat = vec![channel(2, "chat", vec![])];
        s.apply(Event::Server { server: 1, event: ServerEvent::Message(ServerMsg::ChannelsUpdated(only_chat)) });
        assert_eq!(s.current().unwrap().text_channel, Some(2));
        // And then nothing at all: no channel is selected, which shows the empty state.
        s.apply(Event::Server { server: 1, event: ServerEvent::Message(ServerMsg::ChannelsUpdated(vec![])) });
        assert_eq!(s.current().unwrap().text_channel, None);
    }

    #[test]
    fn no_connect_means_no_watching_and_no_speak_shows_as_muted() {
        use fireside_proto::video::{SCREEN_STREAM, ShareSource, VideoStream};
        use fireside_proto::{Channel, ChannelKind, Overwrite};
        let roles = vec![role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE), role(2, 1, Permissions::NONE)];
        let mut sharer = user(2, &[2]);
        sharer.voice_channel = Some(3);
        let mut s = online(roles, vec![user(1, &[]), sharer]);
        let deny = |deny| Overwrite { role: EVERYONE_ROLE, allow: Permissions::NONE, deny };
        let overwrites = vec![deny(Permissions::CONNECT_VOICE | Permissions::SPEAK)];
        let lounge = Channel { kind: ChannelKind::Voice, overwrites, ..channel(3, "Lounge") };
        let msg = |m| Event::Server { server: 1, event: ServerEvent::Message(m) };
        s.apply(msg(ServerMsg::ChannelsUpdated(vec![lounge.clone()])));
        let share = VideoStream {
            sound: false,
            session: 2,
            stream: SCREEN_STREAM,
            channel: 3,
            source: ShareSource::Screen,
            width: 1280,
            height: 720,
            fps: 30,
            viewers: vec![],
            av1: false,
            av1_viewers: vec![],
        };
        s.apply(msg(ServerMsg::VideoStreams(vec![share])));
        let server = s.current().unwrap();
        assert!(!server.may_speak(server.user(2).unwrap()));
        assert!(server.may_speak(server.user(1).unwrap()), "out of voice");

        // Watching (or seeing cameras) would mean joining, which is refused: say so instead of
        // opening a call that waits for streams that never come.
        let refused = Some("You don't have permission to join this voice channel.");
        s.focus_stream(2, SCREEN_STREAM);
        assert!(s.video.focus.is_none() && s.video.call_open.is_none());
        assert_eq!(s.current().unwrap().notice.as_deref(), refused);
        s.current_mut().unwrap().notice = None;
        s.see_cameras(3);
        assert!(s.video.call_open.is_none());
        assert_eq!(s.current().unwrap().notice.as_deref(), refused);

        // Role 2 may speak there.
        let mut lounge = lounge;
        lounge.overwrites.push(Overwrite { role: 2, allow: Permissions::SPEAK, deny: Permissions::NONE });
        s.apply(msg(ServerMsg::ChannelsUpdated(vec![lounge])));
        let server = s.current().unwrap();
        assert!(server.may_speak(server.user(2).unwrap()));
    }

    #[test]
    fn roles_updated_strips_deleted_roles_and_edits_and_deletes_apply() {
        let roles = vec![role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE), role(5, 1, Permissions::ADMINISTRATOR)];
        let mut s = online(roles, vec![user(1, &[5])]);
        assert_eq!(s.current().unwrap().default_settings_tab(), ServerTab::Overview);
        let msg =
            |id| TextMessage { channel: 9, author_uid: "uid1".into(), ..crate::chat_message(id, "u1", 0, "hi", None) };
        s.servers[0].channels.push(channel(9, "general"));
        s.servers[0].messages.insert(9, vec![msg(1), msg(2)]);
        let server_msg = |m| Event::Server { server: 1, event: ServerEvent::Message(m) };
        s.apply(server_msg(ServerMsg::MessageDeleted { channel: 9, message: 1 }));
        assert_eq!(s.servers[0].messages[&9].iter().map(|m| m.id).collect::<Vec<_>>(), vec![2]);

        // An edit replaces the message where it is.
        let edited = TextMessage { body: "hi there".into(), edited_at: Some(5), ..msg(2) };
        s.apply(server_msg(ServerMsg::MessageEdited(edited.clone())));
        assert_eq!(s.servers[0].messages[&9], [edited]);
        // Only your own messages are editable, and only while you may send messages.
        let server = s.current().unwrap();
        assert!(server.can_edit(&msg(2)));
        assert!(!server.can_edit(&TextMessage { author_uid: "uid2".into(), ..msg(2) }));
        // A server from before editing can't.
        s.servers[0].protocol = crate::editing::SINCE - 1;
        assert!(!s.servers[0].can_edit(&msg(2)));
        s.servers[0].protocol = fireside_proto::PROTOCOL_VERSION;

        s.apply(server_msg(ServerMsg::RolesUpdated(vec![role(EVERYONE_ROLE, 0, Permissions::NONE)])));
        let server = s.current().unwrap();
        assert!(server.me().unwrap().roles.is_empty());
        assert!(!server.can(Permissions::SEND_MESSAGES));
        // Your own messages stay deletable without DELETE_MESSAGES, but not editable without
        // SEND_MESSAGES.
        assert!(server.can_delete(&msg(2)));
        assert!(!server.can_edit(&msg(2)));
    }

    #[test]
    fn strict_ranks_decide_assignable_roles() {
        let roles = vec![
            role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE),
            role(1, 1, Permissions::NONE),
            role(2, 2, Permissions::ASSIGN_ROLES),
            role(3, 3, Permissions::ADMINISTRATOR),
        ];
        // An administrator on the top role: it's locked even to them.
        let s = online(roles.clone(), vec![user(1, &[3]), user(2, &[2]), user(3, &[3])]);
        let server = s.current().unwrap();
        let ids = |list: Vec<&Role>| list.iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(server.assignable_roles("uid2", &[2])), vec![2, 1]);
        assert_eq!(ids(server.assignable_roles("uid1", &[3])), vec![2, 1], "yourself, below your top");
        assert!(server.assignable_roles("uid3", &[3]).is_empty(), "an equal can't be changed");
        assert!(!server.hierarchy().outranks_role(server.role(3).unwrap()));

        // Someone with only @everyone (here holding ASSIGN_ROLES through it) outranks nothing.
        let mut roles = roles;
        roles[0].permissions = Permissions::ASSIGN_ROLES;
        let s = online(roles, vec![user(1, &[]), user(2, &[])]);
        let server = s.current().unwrap();
        assert!(server.assignable_roles("uid2", &[]).is_empty());
        assert!(!server.hierarchy().outranks_role(server.role(EVERYONE_ROLE).unwrap()));
    }

    #[test]
    fn members_list_follows_live_updates() {
        let roles = vec![role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE), role(7, 1, Permissions::NONE)];
        let mut s = online(roles, vec![user(1, &[])]);
        let member = |uid: &str, roles: &[RoleId], banned| Member {
            uid: uid.into(),
            nickname: uid.into(),
            avatar: None,
            roles: roles.to_vec(),
            first_seen: 1,
            last_seen: 5,
            banned,
            security_level: 8,
            joined_via: JoinMethod::Invite,
        };
        let server_msg = |m| Event::Server { server: 1, event: ServerEvent::Message(m) };
        s.apply(server_msg(ServerMsg::Members(vec![member("uid1", &[], false), member("away", &[], false)])));
        s.apply(server_msg(ServerMsg::MemberUpdated(member("away", &[7], false))));
        s.apply(server_msg(ServerMsg::UserUpdated(user(1, &[7]))));
        let roles_of = |s: &State, uid: &str| {
            s.servers[0].members.as_ref().unwrap().iter().find(|m| m.uid == uid).map(|m| m.roles.clone())
        };
        assert_eq!(roles_of(&s, "away"), Some(vec![7]));
        assert_eq!(roles_of(&s, "uid1"), Some(vec![7]));
        // Online members sort first.
        assert_eq!(s.servers[0].sorted_members(MemberSort::ACTIVITY)[0].uid, "uid1");

        s.apply(server_msg(ServerMsg::RolesUpdated(vec![role(EVERYONE_ROLE, 0, Permissions::NONE)])));
        assert_eq!(roles_of(&s, "away"), Some(vec![]));
        s.apply(server_msg(ServerMsg::MemberUpdated(member("away", &[], true))));
        assert_eq!(roles_of(&s, "away"), None, "banned members drop out");
    }

    #[test]
    fn offline_section_follows_who_comes_and_goes() {
        let mut s =
            online(vec![role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE)], vec![user(1, &[]), user(2, &[])]);
        let member = |uid: &str, nickname: &str| Member {
            uid: uid.into(),
            nickname: nickname.into(),
            avatar: None,
            roles: Vec::new(),
            first_seen: 1,
            last_seen: 5,
            banned: false,
            security_level: 8,
            joined_via: JoinMethod::Unknown,
        };
        let server_msg = |m| Event::Server { server: 1, event: ServerEvent::Message(m) };
        let offline = |s: &State| -> Vec<String> {
            s.servers[0].offline_members().into_iter().map(|m| m.nickname.clone()).collect()
        };
        assert!(offline(&s).is_empty(), "nothing until the list arrives");
        s.apply(server_msg(ServerMsg::Members(vec![
            member("uid1", "u1"),
            member("uid2", "u2"),
            member("z", "zed"),
            member("a", "Ash"),
        ])));
        assert_eq!(offline(&s), ["Ash", "zed"], "by name, without who's online");

        // Leaving moves them down; someone new appears online, then offline once they leave.
        s.apply(server_msg(ServerMsg::UserLeft { session: 2 }));
        assert_eq!(offline(&s), ["Ash", "u2", "zed"]);
        s.apply(server_msg(ServerMsg::UserJoined(user(3, &[]))));
        assert_eq!(offline(&s), ["Ash", "u2", "zed"]);
        s.apply(server_msg(ServerMsg::UserLeft { session: 3 }));
        assert_eq!(offline(&s), ["Ash", "u2", "u3", "zed"]);

        // Someone invisible looks offline; you never do to yourself.
        let mut ghost = user(4, &[]);
        ghost.uid = "a".into();
        ghost.nickname = "Ash".into();
        ghost.presence = Presence::Invisible;
        s.apply(server_msg(ServerMsg::UserJoined(ghost)));
        assert_eq!(offline(&s), ["Ash", "u2", "u3", "zed"]);
        let mut me = user(1, &[]);
        me.presence = Presence::Invisible;
        s.apply(server_msg(ServerMsg::UserUpdated(me)));
        assert!(!offline(&s).contains(&"u1".to_owned()));

        s.apply(server_msg(ServerMsg::MembersRemoved { uids: vec!["z".into()] }));
        assert_eq!(offline(&s), ["Ash", "u2", "u3"]);
    }

    #[test]
    fn member_table_sorts_pages_and_selects() {
        let roles = vec![
            role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE),
            role(1, 1, Permissions::NONE),
            role(2, 2, Permissions::ASSIGN_ROLES),
        ];
        let mut s = online(roles, vec![user(1, &[2])]);
        s.open_server_settings(ServerTab::Members);
        let member = |i: i64, roles: &[RoleId]| Member {
            uid: format!("m{i:02}"),
            nickname: format!("n{i:02}"),
            avatar: None,
            roles: roles.to_vec(),
            first_seen: i,
            last_seen: i,
            banned: false,
            security_level: (i % 5) as u8,
            joined_via: JoinMethod::Unknown,
        };
        // 30 members; the last one outranks nobody but holds your rank, so isn't selectable.
        let mut list: Vec<Member> = (0..29).map(|i| member(i, &[])).collect();
        list.push(member(29, &[2]));
        let server_msg = |m| Event::Server { server: 1, event: ServerEvent::Message(m) };
        s.apply(server_msg(ServerMsg::Members(list)));

        let uids = |s: &State| -> Vec<String> {
            let page = s.servers[0].member_page(s.server_form.as_ref().unwrap());
            page.rows().iter().map(|m| m.uid.clone()).collect()
        };
        // Name: A to Z, then Z to A, then back to the default order.
        s.sort_members_by(MemberColumn::Name);
        assert_eq!(uids(&s)[0], "m00");
        s.sort_members_by(MemberColumn::Name);
        assert_eq!(uids(&s)[0], "m29");
        s.sort_members_by(MemberColumn::Name);
        assert_eq!(s.form_mut().member_sort, MemberSort::ACTIVITY);
        // Newest first on a first click.
        s.sort_members_by(MemberColumn::Since);
        assert_eq!(uids(&s)[0], "m29");

        // 12 a page: three pages, the last one partial. A new search starts again from page one.
        s.set_member_page(2);
        assert_eq!(uids(&s).len(), 6);
        s.set_member_page(9);
        assert_eq!(s.servers[0].member_page(s.server_form.as_ref().unwrap()).page, 2, "clamped");
        s.form_mut().member_filter = TextEdit::new("n2");
        assert_eq!(uids(&s), ["m29", "m28", "m27", "m26", "m25", "m24", "m23", "m22", "m21", "m20"]);
        s.form_mut().member_filter = TextEdit::new("");
        s.sort_members_by(MemberColumn::Since);
        s.sort_members_by(MemberColumn::Since);
        assert_eq!(uids(&s)[0], "m29", "a sort change goes back to page one");

        // The header box takes everyone selectable on the page, then clears them.
        s.toggle_member_page_selected();
        assert_eq!(s.form_mut().member_selection.len(), 11);
        assert!(!s.form_mut().member_selection.contains("m29"));
        s.toggle_member_page_selected();
        assert!(s.form_mut().member_selection.is_empty());

        // Pruned members leave the list and the selection.
        s.toggle_member_selected("m05");
        s.toggle_member_selected("m06");
        s.apply(server_msg(ServerMsg::MembersRemoved { uids: vec!["m05".into()] }));
        assert_eq!(s.servers[0].members.as_ref().unwrap().len(), 29);
        assert_eq!(s.form_mut().member_selection.iter().collect::<Vec<_>>(), ["m06"]);
    }

    #[test]
    fn a_draft_never_follows_a_channel_taken_away() {
        let mut s = online(vec![role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE)], vec![user(1, &[])]);
        let server_msg = |m| Event::Server { server: 1, event: ServerEvent::Message(m) };
        s.apply(server_msg(ServerMsg::ChannelsUpdated(vec![channel(1, "general"), channel(2, "staff")])));
        let write = |s: &mut State| {
            s.draft = TextEdit::new("@Alex the staff plan");
            s.chosen_pings = vec![("Alex".to_owned(), Target::Person("alex".into()))];
        };

        // Switching channels yourself keeps what you're writing, as does an update that keeps it.
        write(&mut s);
        s.select_text_channel(2);
        assert_eq!(s.draft.text, "@Alex the staff plan");
        s.apply(server_msg(ServerMsg::ChannelsUpdated(vec![
            channel(1, "general"),
            channel(2, "staff"),
            channel(3, "new"),
        ])));
        assert_eq!(s.draft.text, "@Alex the staff plan");
        assert_eq!(s.chosen_pings.len(), 1);
        assert_eq!(s.servers[0].notice, None);

        // #staff goes away: the composer lands in #general, without the draft or its picks.
        s.apply(server_msg(ServerMsg::ChannelsUpdated(vec![channel(1, "general"), channel(3, "new")])));
        assert_eq!(s.servers[0].text_channel, Some(1));
        assert_eq!(s.draft.text, "");
        assert!(s.chosen_pings.is_empty());
        let notice = s.servers[0].notice.clone().unwrap();
        assert!(notice.contains("#staff") && notice.contains("cleared"), "{notice}");

        // Also when it's gone by the time you reconnect.
        write(&mut s);
        let info = s.servers[0].info.clone().unwrap();
        s.apply(Event::Server { server: 1, event: ServerEvent::Disconnected { reason: "disconnected".into() } });
        let event = ServerEvent::Connected {
            version: fireside_proto::PROTOCOL_VERSION,
            session: 1,
            info,
            roles: vec![role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE)],
            channels: vec![channel(3, "new")],
            users: vec![user(1, &[])],
            categories: vec![],
        };
        s.apply(Event::Server { server: 1, event });
        assert_eq!(s.servers[0].text_channel, Some(3));
        assert_eq!(s.draft.text, "");
        assert!(s.chosen_pings.is_empty());
        assert!(s.servers[0].notice.as_deref().unwrap().contains("#general"));
    }

    #[test]
    fn channels_with_new_messages_from_others_are_unread_until_you_look() {
        let mut s =
            online(vec![role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE)], vec![user(1, &[]), user(2, &[])]);
        let text = |id: ChannelId| channel(id, &format!("c{id}"));
        let server_msg = |m| Event::Server { server: 1, event: ServerEvent::Message(m) };
        let said = |id, channel, author: &str| {
            let message = crate::chat_message(id, author, 0, "hi", None);
            server_msg(ServerMsg::Text(TextMessage { channel, author_uid: author.into(), ..message }))
        };
        let unread = |s: &State| -> Vec<ChannelId> { (1..=2).filter(|id| s.servers[0].reads.is_unread(*id)).collect() };
        s.apply(server_msg(ServerMsg::ChannelsUpdated(vec![text(1), text(2)])));
        for channel in [1, 2] {
            let read = fireside_proto::ChannelRead { channel, ..Default::default() };
            s.apply(server_msg(ServerMsg::ReadState(vec![read])));
            s.apply(server_msg(ServerMsg::History { channel, messages: Vec::new() }));
        }
        s.select_text_channel(1);

        // Someone else writes in the channel you're not looking at; yours never counts.
        s.apply(said(1, 2, "uid2"));
        s.apply(said(2, 1, "uid2"));
        assert_eq!(unread(&s), [2]);
        s.select_text_channel(2);
        s.apply(said(3, 1, "uid1"));
        assert!(unread(&s).is_empty());

        // With the window in the background even the open channel collects them, until you're back.
        s.window_focus(false);
        s.apply(said(4, 2, "uid2"));
        assert_eq!(unread(&s), [2]);
        s.window_focus(true);
        assert!(unread(&s).is_empty());

        // A channel that goes away takes its unread mark with it.
        s.apply(said(5, 1, "uid2"));
        s.apply(server_msg(ServerMsg::ChannelsUpdated(vec![text(2)])));
        assert!(unread(&s).is_empty());
    }

    #[test]
    fn prune_counts_match_their_options() {
        let mut s = online(vec![role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE)], vec![user(1, &[])]);
        let server_msg = |m| Event::Server { server: 1, event: ServerEvent::Message(m) };
        s.open_prune();
        s.set_prune_options(PruneOptions { days: 90, include_roles: false });
        assert_eq!(s.prune_count(), None, "still counting");
        // The answer to the first (30 day) dry run arrives after the options changed.
        s.apply(server_msg(ServerMsg::PruneResult { count: 9, dry_run: true }));
        assert_eq!(s.prune_count(), None, "stale count isn't shown");
        s.apply(server_msg(ServerMsg::PruneResult { count: 5, dry_run: true }));
        assert_eq!(s.prune_count(), Some(5));
        s.set_prune_options(PruneOptions { days: 90, include_roles: true });
        assert_eq!(s.prune_count(), None);
        s.apply(server_msg(ServerMsg::PruneResult { count: 1, dry_run: false }));
        assert_eq!(s.servers[0].members_notice.as_deref(), Some("Pruned 1 member."));
    }

    /// Dry runs the server never answers don't leave later counts under the wrong options.
    #[test]
    fn prune_counts_outlast_lost_and_refused_dry_runs() {
        let mut s = online(vec![role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE)], vec![user(1, &[])]);
        let back = crate::reads::tests::signed_in(&s, fireside_proto::PROTOCOL_VERSION);
        let server = |event| Event::Server { server: 1, event };
        let count = |count| server(ServerEvent::Message(ServerMsg::PruneResult { count, dry_run: true }));
        s.open_prune();
        s.apply(server(ServerEvent::Disconnected { reason: "lost".into() }));
        s.set_prune_options(PruneOptions { days: 90, include_roles: false });
        assert!(s.servers[0].prune_queue.is_empty(), "nobody to answer it");
        // Back online it's asked for by itself.
        s.apply(server(back));
        s.apply(count(4));
        assert_eq!(s.prune_count(), Some(4));

        s.set_prune_options(PruneOptions { days: 180, include_roles: false });
        s.apply(server(ServerEvent::Message(ServerMsg::Error { message: "you can't prune members".into() })));
        s.set_prune_options(PruneOptions { days: 365, include_roles: false });
        s.apply(count(2));
        assert_eq!(s.prune_count(), Some(2));
    }

    /// The server may turn you away before it looks at an invite's key, so it's sent until you're in.
    #[test]
    fn an_invites_key_is_kept_until_it_gets_you_in() {
        let mut s = online(vec![role(EVERYONE_ROLE, 0, Permissions::DEFAULT_EVERYONE)], vec![user(1, &[])]);
        let back = crate::reads::tests::signed_in(&s, fireside_proto::PROTOCOL_VERSION);
        let (core, mut rx) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        s.servers[0].pending_key = Some("tok".into());
        let mut sent = |s: &mut State| {
            s.connect(0);
            std::iter::from_fn(|| rx.try_recv().ok()).find_map(|c| match c {
                Command::Connect { privilege_key, .. } => Some(privilege_key),
                _ => None,
            })
        };
        let server = |event| Event::Server { server: 1, event };
        assert_eq!(sent(&mut s), Some(Some("tok".into())));
        s.apply(server(ServerEvent::Rejected(RejectReason::SecurityLevelTooLow { required: 9, have: 8 })));
        s.apply(server(ServerEvent::Disconnected { reason: "rejected".into() }));
        assert_eq!(sent(&mut s), Some(Some("tok".into())));
        s.apply(server(back));
        assert_eq!(sent(&mut s), Some(None));
    }

    #[test]
    fn role_editor_tracks_unsaved_changes() {
        let mut r = role(4, 1, Permissions::NONE);
        r.color = Some(0x112233);
        let mut editor = RoleEditor::of(&r);
        assert!(!editor.dirty());
        editor.color = TextEdit::new("#112233");
        assert!(!editor.dirty());
        editor.permissions = Permissions::SET_TOPICS;
        assert!(editor.dirty());
    }
}
