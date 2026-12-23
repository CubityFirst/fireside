//! Notification settings and alerts: which messages play the chime and flash the taskbar.
//!
//! What applies where is worked out in [`fireside_core::notifications`]; this holds the settings
//! of the identity in use, changes them from the menus and the settings page
//! (`ui::notifications`), and sends the alerts. Unread marks and mention counts are kept in
//! `reads.rs`, whatever's set here.

use std::path::PathBuf;

use fireside_core::notifications::{self, Effective, Kind, Level, LoadError, Notifications, Rule, Source, Temporary};
use fireside_core::{Command, Uid};
use fireside_proto::{ChannelId, ChannelKind, PRESENCE_VERSION, Presence, TextMessage};
use rune::{Cx, PopupItem, PopupMenu, Tx};
use web_time::Instant;

use crate::slow_mode::now_ms;
use crate::state::{Server, ServerTab, State};

const MINUTE_MS: i64 = 60_000;

/// How long a temporary level can last, in minutes. 0 is until it's taken off.
const DURATIONS: [(i64, &str); 6] = [
    (15, "For 15 minutes"),
    (60, "For 1 hour"),
    (3 * 60, "For 3 hours"),
    (8 * 60, "For 8 hours"),
    (24 * 60, "For 24 hours"),
    (0, "Until I turn it back on"),
];

/// How a message gets your attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Alert {
    pub sound: bool,
    /// Flash the taskbar button.
    pub flash: bool,
}

#[derive(Default)]
pub struct Notify {
    /// The settings of the identity in use.
    pub rules: Notifications,
    /// Why they couldn't be read, if so. They're still in the file, so it isn't written over.
    unloaded: Option<LoadError>,
    /// The start of the clock temporary levels are measured by.
    since: Option<Instant>,
    /// How many times they were saved, for tests.
    #[cfg(test)]
    saves: usize,
    /// Every alert sent, for tests: there's no window to flash in them.
    #[cfg(test)]
    pub sent: Vec<Alert>,
}

/// A change to what's set on a server or channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The lasting level. `None` inherits it.
    Level(Option<Level>),
    /// A level for this many minutes, over the lasting one (0: until it's taken off).
    ForAWhile(Level, i64),
    /// Takes the temporary level off.
    EndTemporary,
    IgnoreMass(Option<bool>),
    /// Everything back to inherited.
    Reset,
}

pub fn level_label(level: Level) -> &'static str {
    match level {
        Level::All => "All messages",
        Level::Mentions => "Only @mentions",
        Level::Nothing => "Nothing",
    }
}

/// `1 min`, `2 h` or `2 h 5 min`, rounded up.
fn time_left(until: i64, now: i64) -> String {
    let minutes = ((until - now).max(0) + MINUTE_MS - 1) / MINUTE_MS;
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

/// What applies, in a few words, with the time left on it: `Muted, 38 min left`.
pub fn summary(e: &Effective, now: i64) -> String {
    let what = if e.is_temporary() && e.level == Level::Nothing { "Muted" } else { level_label(e.level) };
    match e.until {
        Some(until) => format!("{what}, {} left", time_left(until, now)),
        None => what.to_owned(),
    }
}

/// Prefix of the menu ids handled by [`State::notify_pick`].
const MENU: &str = "notify/";

fn level_key(level: Level) -> &'static str {
    match level {
        Level::All => "all",
        Level::Mentions => "mentions",
        Level::Nothing => "nothing",
    }
}

fn parse_level(key: &str) -> Option<Level> {
    [Level::All, Level::Mentions, Level::Nothing].into_iter().find(|l| level_key(*l) == key)
}

/// Reads a menu id, after its prefix.
fn parse_change(id: &str) -> Option<Change> {
    let parts: Vec<&str> = id.split('/').collect();
    Some(match parts[..] {
        ["level", "inherit"] => Change::Level(None),
        ["level", level] => Change::Level(Some(parse_level(level)?)),
        ["for", level, minutes] => Change::ForAWhile(parse_level(level)?, minutes.parse().ok()?),
        ["mass", "inherit"] => Change::IgnoreMass(None),
        ["mass", "ignore"] => Change::IgnoreMass(Some(true)),
        ["mass", "alert"] => Change::IgnoreMass(Some(false)),
        ["end"] => Change::EndTemporary,
        ["reset"] => Change::Reset,
        _ => return None,
    })
}

fn durations(level: Level) -> PopupMenu {
    let item =
        |(minutes, label): (i64, &str)| PopupItem::new(format!("{MENU}for/{}/{minutes}", level_key(level)), label);
    PopupMenu::new().items(DURATIONS.map(item))
}

impl Server {
    /// How a message that has just arrived concerns you, or `None` if it's your own (from any
    /// device) or you aren't signed in.
    fn message_kind(&self, message: &TextMessage) -> Option<Kind> {
        let me = self.me().filter(|me| me.uid != message.author_uid)?;
        Some(if Self::names(me, message) {
            Kind::Direct
        } else if message.mass.is_some() {
            Kind::Mass
        } else {
            Kind::Ordinary
        })
    }
}

impl State {
    /// Reads the settings of the identity in use, in place of whoever's were there.
    pub fn load_notifications(&mut self) {
        self.notify.unloaded = None;
        self.read_notifications();
    }

    /// Where the settings of the identity in use are kept.
    fn notifications_file(&self) -> Option<PathBuf> {
        Some(self.identities.paths.as_ref()?.notifications(Uid::parse(&self.me.uid)?))
    }

    /// Tries again to read settings that couldn't be read: the file may only have been locked.
    /// Called before they're used, changed or shown.
    pub(crate) fn retry_notifications(&mut self) {
        if matches!(self.notify.unloaded, Some(LoadError::Unreadable(_))) {
            self.read_notifications();
        }
    }

    fn read_notifications(&mut self) {
        self.notify.rules = Notifications::default();
        let Some(path) = self.notifications_file() else { return };
        let known = self.notify.unloaded.take();
        match Notifications::load(&path) {
            Ok(rules) => self.notify.rules = rules,
            Err(e) => {
                tracing::error!("couldn't load notification settings: {e}");
                // Told once, not each time it's tried again.
                if known.as_ref() != Some(&e) {
                    self.error = Some(match &e {
                        LoadError::Damaged(_) => "Your notification settings are damaged, so every server is back to \
                                                  the default. If you change any, the damaged file is kept beside \
                                                  the new one."
                            .into(),
                        LoadError::Unreadable(_) => format!(
                            "Couldn't load your notification settings, so every server has the default for now: {e}"
                        ),
                    });
                }
                self.notify.unloaded = Some(e);
            }
        }
        self.notify_clock();
    }

    /// Ends temporary levels whose time is up, and minds the clock being set back. True if that
    /// changed anything.
    pub fn notify_clock(&mut self) -> bool {
        let changed = self.keep_notify_time();
        if changed {
            self.save_notifications();
        }
        changed
    }

    fn keep_notify_time(&mut self) -> bool {
        let running = self.notify.since.get_or_insert_with(Instant::now).elapsed();
        self.notify.rules.keep_time(now_ms(), running.as_millis() as i64)
    }

    fn save_notifications(&mut self) {
        #[cfg(test)]
        {
            self.notify.saves += 1;
        }
        let Some(path) = self.notifications_file() else { return };
        let saved = match &self.notify.unloaded {
            None => Ok(()),
            Some(LoadError::Damaged(_)) => notifications::set_aside(&path).map_err(Into::into),
            Some(e) => Err(e.clone().into()),
        };
        let saved = saved.and_then(|()| {
            self.notify.unloaded = None;
            self.notify.rules.save(&path)
        });
        if let Err(e) = saved {
            self.error = Some(format!("Couldn't save your notification settings: {e:#}"));
        }
    }

    /// A server's certificate was just learned: ties what's set on it to that certificate.
    pub fn notify_learned(&mut self, index: usize) {
        if self.notify.rules.learned(&self.servers[index].bookmark) {
            self.save_notifications();
        }
    }

    /// Drops what's set on a server you've left, by any identity on this device.
    pub fn forget_notifications(&mut self, server: u64) {
        self.notify.rules.forget(server);
        if let Some(paths) = &self.identities.paths {
            notifications::forget_server(paths, server);
        }
    }

    /// What applies to `server`, or to one of its channels, at `now`.
    pub fn notify_level(&self, server: &Server, channel: Option<ChannelId>, now: i64) -> Effective {
        self.notify.rules.effective(&server.bookmark, channel, now)
    }

    /// What's been set on `server`, or on one of its channels.
    pub fn notify_rule(&self, server: &Server, channel: Option<ChannelId>) -> Rule {
        self.notify.rules.rule(&server.bookmark, channel).cloned().unwrap_or_default()
    }

    /// Why `e` applies to `channel`, and what will once the server isn't muted, for the settings
    /// page.
    pub fn notify_why(&self, server: &Server, channel: ChannelId, e: &Effective, now: i64) -> String {
        let mut why = source_words(e).to_owned();
        let after = self.notify.rules.after_server(&server.bookmark, channel, now);
        if e.source == Source::ServerTemporary && matches!(after.source, Source::Channel | Source::ChannelTemporary) {
            // Without the time left on it, which would be counted from now.
            why.push_str(&format!(" · then {}", summary(&Effective { until: None, ..after }, now)));
        } else if e.ignore_mass && e.level == Level::Mentions {
            why.push_str(" · ignores @everyone and @here");
        } else if self.notify_rule(server, Some(channel)).ignore_mass.is_some() {
            why.push_str(" · its own @everyone setting");
        }
        why
    }

    /// Changes what's set on the server with bookmark id `server`, or on one of its channels.
    pub fn change_notify(&mut self, server: u64, channel: Option<ChannelId>, change: Change) {
        self.change_notify_on(server, &[channel], change);
    }

    /// Resets what's set on these channels of a server.
    pub fn clear_notify(&mut self, server: u64, channels: &[ChannelId]) {
        let channels: Vec<_> = channels.iter().copied().map(Some).collect();
        self.change_notify_on(server, &channels, Change::Reset);
    }

    fn change_notify_on(&mut self, server: u64, channels: &[Option<ChannelId>], change: Change) {
        self.retry_notifications();
        // Made now, it would be lost or replace everything that's in the file.
        if let Some(e @ LoadError::Unreadable(_)) = &self.notify.unloaded {
            self.error = Some(format!("Your notification settings can't be changed until they're loaded: {e}"));
            return;
        }
        let Some(server) = self.servers.iter().find(|s| s.bookmark.id == server) else { return };
        let now = now_ms();
        for channel in channels {
            self.notify.rules.edit(&server.bookmark, *channel, now, |rule| match change {
                Change::Level(level) => rule.level = level,
                Change::ForAWhile(level, minutes) => {
                    let until = (minutes > 0).then(|| now + minutes * MINUTE_MS);
                    rule.temporary = Some(Temporary::new(level, now, until));
                }
                Change::EndTemporary => rule.temporary = None,
                Change::IgnoreMass(ignore) => rule.ignore_mass = ignore,
                Change::Reset => *rule = Rule::default(),
            });
        }
        // Its time runs from here.
        self.keep_notify_time();
        self.save_notifications();
    }

    /// Channels with something set on them that aren't in the list: deleted, or hidden from you.
    pub fn notify_unlisted(&self, server: &Server) -> Vec<ChannelId> {
        self.notify.rules.channels(&server.bookmark).filter(|id| server.channel(*id).is_none()).collect()
    }

    // -----------------------------------------------------------------------------------------
    // Menus

    /// The notifications menu of `server`, or of one of its channels. Its picks go to
    /// [`Self::notify_pick`].
    pub fn notify_menu(&self, server: &Server, channel: Option<ChannelId>) -> PopupMenu {
        let now = now_ms();
        let rule = self.notify_rule(server, channel);
        let server_level = self.notify_level(server, None, now);
        let id = |what: &str| format!("{MENU}{what}");
        let left = |t: Temporary| t.until.map_or(String::new(), |until| format!(" ({} left)", time_left(until, now)));
        let end = |t: Temporary, muted: &str| match t.level {
            Level::Nothing => format!("{muted}{}", left(t)),
            level => format!("Stop \u{201c}{}\u{201d}{}", level_label(level), left(t)),
        };

        let voice = channel.and_then(|id| server.channel(id)).is_some_and(|c| c.kind == ChannelKind::Voice);
        let mute = match channel {
            None => "Mute server",
            // It isn't the call that goes quiet.
            Some(_) if voice => "Mute chat",
            Some(_) => "Mute channel",
        };

        let mut menu = PopupMenu::new();
        // What's muting it now comes first, so unmuting is one click away.
        if let Some(t) = rule.temporary(now) {
            menu = menu.item(PopupItem::new(id("end"), end(t, "Unmute")));
        }
        if channel.is_some()
            && let Some(t) = self.notify_rule(server, None).temporary(now).filter(|t| t.level == Level::Nothing)
        {
            menu = menu.item(PopupItem::new(id("end-server"), end(t, "Unmute the whole server")));
        }
        if !menu.entries().is_empty() {
            menu = menu.separator();
        }
        let others = PopupMenu::new()
            .submenu(level_label(Level::All), durations(Level::All))
            .submenu(level_label(Level::Mentions), durations(Level::Mentions));
        menu = menu.submenu(mute, durations(Level::Nothing)).submenu("Change for a while", others).separator();

        if channel.is_some() {
            let inherited = self.notify.rules.lasting(&server.bookmark, None).level;
            let label = format!("Use the server's setting ({})", level_label(inherited));
            menu = menu.item(PopupItem::new(id("level/inherit"), label).checked(rule.level.is_none()));
        }
        // On the server, Fireside's default shows as what it is.
        let set = rule.level.or((channel.is_none()).then(Level::default));
        for level in [Level::All, Level::Mentions, Level::Nothing] {
            let item = PopupItem::new(id(&format!("level/{}", level_key(level))), level_label(level));
            menu = menu.item(item.checked(set == Some(level)));
        }
        menu = menu.separator();
        if channel.is_some() {
            let inherited = if server_level.ignore_mass { "Ignore" } else { "Alert me" };
            let mass = PopupMenu::new()
                .item(
                    PopupItem::new(id("mass/inherit"), format!("Use the server's setting ({inherited})"))
                        .checked(rule.ignore_mass.is_none()),
                )
                .item(PopupItem::new(id("mass/alert"), "Alert me").checked(rule.ignore_mass == Some(false)))
                .item(PopupItem::new(id("mass/ignore"), "Ignore").checked(rule.ignore_mass == Some(true)));
            menu = menu.submenu("@everyone and @here", mass);
        } else {
            let ignoring = rule.ignore_mass == Some(true);
            let flip = if ignoring { "mass/inherit" } else { "mass/ignore" };
            menu = menu.item(PopupItem::new(id(flip), "Ignore @everyone and @here").checked(ignoring));
        }
        let reset = if channel.is_some() { "Reset to the server's settings" } else { "Reset to default" };
        menu.item(PopupItem::new(id("reset"), reset).enabled(!rule.is_empty()))
            .separator()
            .item(PopupItem::new(id("settings"), "Notification settings…"))
    }

    /// Handles a pick from [`Self::notify_menu`]. Ignores other menu ids.
    pub fn notify_pick(&mut self, server: u64, channel: Option<ChannelId>, pick: &str) {
        match pick.strip_prefix(MENU) {
            Some("settings") => {
                if let Some(index) = self.servers.iter().position(|s| s.bookmark.id == server) {
                    // Not `select`: that shows its chat, which marks it read.
                    self.choose(index);
                    self.open_server_settings(ServerTab::Notifications);
                }
            }
            Some("end-server") => self.change_notify(server, None, Change::EndTemporary),
            Some(id) => {
                if let Some(change) = parse_change(id) {
                    self.change_notify(server, channel, change);
                }
            }
            None => {}
        }
    }

    /// Mutes the selected server for a while, or gives it another level for one.
    pub fn open_for_a_while_menu(&mut self, anchor: String, tx: &mut Tx) {
        self.retry_notifications();
        let Some(id) = self.current().map(|s| s.bookmark.id) else { return };
        let menu = durations(Level::Nothing)
            .separator()
            .submenu("All messages instead", durations(Level::All))
            .submenu("Only @mentions instead", durations(Level::Mentions));
        tx.popup_menu(menu, anchor, move |s: &mut State, pick, _| {
            if let Some(pick) = pick {
                s.notify_pick(id, None, pick);
            }
        });
    }

    /// Opens the selected server's notifications menu, or one of its channels', at `anchor`.
    pub fn open_notify_menu(&mut self, channel: Option<ChannelId>, anchor: String, tx: &mut Tx) {
        self.retry_notifications();
        let Some(server) = self.current() else { return };
        let id = server.bookmark.id;
        tx.popup_menu(self.notify_menu(server, channel), anchor, move |s: &mut State, pick, _| {
            if let Some(pick) = pick {
                s.notify_pick(id, channel, pick);
            }
        });
    }

    // -----------------------------------------------------------------------------------------
    // Alerts

    /// Whether you're on Do Not Disturb as far as server `index` goes: your status there, or on
    /// one too old to have statuses, the one you show elsewhere.
    pub fn do_not_disturb(&self, index: usize) -> bool {
        let Some(server) = self.servers.get(index) else { return false };
        let me = if server.supports(PRESENCE_VERSION) { server.me() } else { self.my_info() };
        me.is_some_and(|u| u.presence == Presence::DoNotDisturb)
    }

    /// Whether `message`, which has just arrived on server `index` somewhere you aren't looking,
    /// should alert you. The one place that decides it.
    pub(crate) fn should_alert(&mut self, index: usize, message: &TextMessage) -> bool {
        self.retry_notifications();
        self.notify_clock();
        let server = &self.servers[index];
        let level = self.notify_level(server, Some(message.channel), now_ms());
        server.message_kind(message).is_some_and(|kind| level.alerts(kind))
    }

    /// Alerts you to a message on server `index`, somewhere you aren't looking. Do Not Disturb
    /// there keeps it quiet, being deafened silences the sound, and either can be turned off in
    /// your settings.
    pub(crate) fn alert(&mut self, index: usize) {
        let quiet = self.do_not_disturb(index);
        let deaf = self.settings.self_deaf || self.held_deaf;
        let alert = Alert {
            sound: self.settings.mention_sound && !deaf && !quiet,
            flash: self.settings.mention_flash && !self.window_focused && !quiet,
        };
        if alert.sound {
            self.command(Command::PlayMentionCue);
        }
        if alert.flash
            && let Some(window) = &self.window
        {
            window.flash(true);
        }
        #[cfg(test)]
        self.notify.sent.push(alert);
    }
}

/// Where a level comes from.
fn source_words(e: &Effective) -> &'static str {
    match e.source {
        Source::Default => "Fireside's default",
        Source::Server => "From the server",
        Source::ServerTemporary if e.level == Level::Nothing => "The whole server is muted",
        Source::ServerTemporary => "From the server, for now",
        Source::Channel => "Set on this channel",
        Source::ChannelTemporary => "Set on this channel, for now",
    }
}

/// Rebuilds the view when a shown time left changes, or a temporary level ends.
pub fn wake(s: &State, cx: &mut Cx<State>) {
    let now = now_ms();
    // Labels round up to whole minutes, so each changes as its remainder crosses one.
    if let Some(next) = s.notify.rules.endings(now).map(|until| next_change(until, now)).min() {
        cx.wake_at_unix(next);
    }
}

fn next_change(until: i64, now: i64) -> i64 {
    until - (until - now - 1) / MINUTE_MS * MINUTE_MS
}

#[cfg(test)]
mod tests {
    use fireside_core::store::{Bookmark, Paths, Settings};
    use fireside_core::{CoreHandle, Event, Identity, IdentitySummary, ServerEvent};
    use fireside_proto::{
        Channel, ChannelRead, ClientMsg, EVERYONE_ROLE, MassMention, Permissions, Role, ServerInfo, ServerMsg,
        UserInfo, VOICE_CHAT_SINCE, VoiceSettings,
    };
    use rune::{Env, Runtime};

    use super::*;
    use crate::bans::Removed;
    use crate::state::{Page, Status};

    /// The commands the app sent the core.
    struct Commands(Box<dyn FnMut() -> Option<Command>>);

    impl Commands {
        /// How many times the chime was asked for since the last call.
        fn chimes(&mut self) -> usize {
            std::iter::from_fn(&mut self.0).filter(|c| matches!(c, Command::PlayMentionCue)).count()
        }

        /// What was sent to servers since the last call.
        fn sent(&mut self) -> Vec<ClientMsg> {
            let sent = std::iter::from_fn(&mut self.0).filter_map(|c| match c {
                Command::Send { msg, .. } => Some(msg),
                _ => None,
            });
            sent.collect()
        }
    }

    const ROLE: i64 = 7;

    fn summary_of(identity: &Identity) -> IdentitySummary {
        IdentitySummary::of(identity, None)
    }

    fn bookmark(id: u64) -> Bookmark {
        Bookmark { id, name: format!("s{id}"), address: format!("host{id}"), fingerprint: Some(format!("f{id}")) }
    }

    fn user(session: u32, uid: &str) -> UserInfo {
        UserInfo {
            session,
            uid: uid.into(),
            nickname: format!("u{session}"),
            avatar: None,
            roles: if session == 1 { vec![ROLE] } else { vec![] },
            first_seen: 0,
            voice_channel: None,
            voice: Default::default(),
            security_level: 8,
            profile: Default::default(),
            public_key: [0; 32],
            presence: Default::default(),
            idle: false,
            entry_sound: None,
        }
    }

    fn connected(uid: &str, version: u32) -> ServerEvent {
        let channel = |id| Channel {
            id,
            name: format!("c{id}"),
            kind: ChannelKind::Text,
            position: id as i32,
            voice: VoiceSettings::default(),
            topic: String::new(),
            category: None,
            slow_mode_secs: 0,
            overwrites: Vec::new(),
        };
        let role = |id, permissions| Role {
            id,
            name: format!("r{id}"),
            color: None,
            permissions,
            position: 0,
            hoist: false,
            mentionable: true,
            icon: None,
            color_end: None,
        };
        ServerEvent::Connected {
            version,
            session: 1,
            info: ServerInfo {
                name: "s".into(),
                motd: String::new(),
                min_security_level: 0,
                icon: None,
                emoji: Vec::new(),
                direct_messages: false,
                sounds: Vec::new(),
                attachments: None,
            },
            roles: vec![role(EVERYONE_ROLE, Permissions::DEFAULT_EVERYONE), role(ROLE, Permissions::NONE)],
            channels: vec![channel(1), channel(2), channel(3)],
            users: vec![user(1, uid), user(2, "them")],
            categories: vec![],
        }
    }

    /// Two servers with the same channel ids, both connected, looking at channel 1 of the first.
    fn app() -> (State, Commands) {
        let me = Identity::generate("me").unwrap();
        app_as(&me, None)
    }

    fn app_as(me: &Identity, home: Option<PathBuf>) -> (State, Commands) {
        let (core, mut rx) = CoreHandle::detached();
        let bookmarks = vec![bookmark(1), bookmark(2)];
        let mut s = State::new(summary_of(me), bookmarks, Settings::default(), Some(core), None, None);
        s.identities.paths = home.map(|dir| Paths { dir });
        s.load_notifications();
        connect(&mut s);
        s.select(0);
        let mut commands = Commands(Box::new(move || rx.try_recv().ok()));
        commands.chimes();
        (s, commands)
    }

    fn on(s: &mut State, server: u64, event: ServerEvent) {
        s.apply(Event::Server { server, event });
    }

    fn connect(s: &mut State) {
        let uid = s.me.uid.clone();
        for server in [1, 2] {
            on(s, server, connected(&uid, fireside_proto::PROTOCOL_VERSION));
        }
    }

    fn message(channel: ChannelId) -> TextMessage {
        use std::sync::atomic::{AtomicI64, Ordering};
        static ID: AtomicI64 = AtomicI64::new(1);
        TextMessage {
            id: ID.fetch_add(1, Ordering::Relaxed),
            channel,
            author_uid: "them".into(),
            author_nickname: "them".into(),
            body: "hi".into(),
            sent_at: 0,
            pings: Vec::new(),
            mass: None,
            role_pings: Vec::new(),
            reply: None,
            edited_at: None,
            pinned: None,
            reactions: Vec::new(),
            attachments: Vec::new(),
        }
    }

    /// Delivers a message, and says how it alerted you.
    fn deliver(s: &mut State, server: u64, m: TextMessage) -> Option<Alert> {
        s.notify.sent.clear();
        on(s, server, ServerEvent::Message(ServerMsg::Text(m)));
        assert!(s.notify.sent.len() <= 1, "one message, one alert");
        s.notify.sent.pop()
    }

    fn at_me(s: &State, channel: ChannelId) -> TextMessage {
        TextMessage { pings: vec![s.me.uid.clone()], ..message(channel) }
    }

    fn mass(channel: ChannelId, mass: MassMention) -> TextMessage {
        TextMessage { mass: Some(mass), ..message(channel) }
    }

    fn at_role(channel: ChannelId) -> TextMessage {
        TextMessage { role_pings: vec![ROLE], ..message(channel) }
    }

    const SOUND: Option<Alert> = Some(Alert { sound: true, flash: false });

    /// Ends every temporary level, as if its time had come.
    fn run_out(s: &mut State, server: usize, channel: Option<ChannelId>) {
        let bookmark = s.servers[server].bookmark.clone();
        s.notify.rules.edit(&bookmark, channel, 0, |r| {
            r.temporary.as_mut().expect("a temporary level").until = Some(now_ms() - 1);
        });
    }

    #[test]
    fn only_mentions_alert_until_you_change_it() {
        let (mut s, mut commands) = app();
        assert_eq!(deliver(&mut s, 1, message(2)), None);
        assert_eq!(commands.chimes(), 0);
        let m = at_me(&s, 2);
        assert_eq!(deliver(&mut s, 1, m), SOUND);
        assert_eq!(deliver(&mut s, 1, at_role(2)), SOUND);
        assert_eq!(deliver(&mut s, 1, mass(2, MassMention::Everyone)), SOUND);
        assert_eq!(deliver(&mut s, 1, mass(2, MassMention::Here)), SOUND);
        assert_eq!(commands.chimes(), 4, "the core is asked to play each");
        assert_eq!(s.servers[0].reads.mentions(2), 4);
    }

    #[test]
    fn levels_apply_per_channel_and_server() {
        let (mut s, mut commands) = app();
        s.change_notify(1, None, Change::Level(Some(Level::All)));
        s.change_notify(1, Some(3), Change::Level(Some(Level::Nothing)));
        assert_eq!(deliver(&mut s, 1, message(2)), SOUND);
        assert_eq!(deliver(&mut s, 1, message(3)), None);
        // The other server, in the background, has the same channel ids and none of this.
        assert_eq!(deliver(&mut s, 2, message(2)), None);
        let m = at_me(&s, 3);
        assert_eq!(deliver(&mut s, 2, m), SOUND);
        assert_eq!(commands.chimes(), 2);
        // Muted channels still count what you missed.
        let m = at_me(&s, 3);
        assert_eq!(deliver(&mut s, 1, m), None);
        assert_eq!((s.servers[0].reads.unread(3), s.servers[0].reads.mentions(3)), (2, 1));
        // Back to the server's setting.
        s.change_notify(1, Some(3), Change::Level(None));
        assert_eq!(deliver(&mut s, 1, message(3)), SOUND);
    }

    #[test]
    fn ignoring_mass_mentions_leaves_the_ones_that_name_you() {
        let (mut s, mut commands) = app();
        s.change_notify(1, None, Change::IgnoreMass(Some(true)));
        for m in [mass(2, MassMention::Everyone), mass(2, MassMention::Here)] {
            assert_eq!(deliver(&mut s, 1, m), None);
        }
        assert_eq!(s.servers[0].reads.mentions(2), 2, "still counted");
        let me = s.me.uid.clone();
        let everyone = || mass(2, MassMention::Everyone);
        assert_eq!(deliver(&mut s, 1, TextMessage { pings: vec![me.clone()], ..everyone() }), SOUND);
        assert_eq!(deliver(&mut s, 1, TextMessage { role_pings: vec![ROLE], ..everyone() }), SOUND);
        // Someone else's name or role doesn't count.
        let other = TextMessage { pings: vec!["x".into()], role_pings: vec![99], ..everyone() };
        assert_eq!(deliver(&mut s, 1, other), None);
        // A reply that pings you carries your UID without naming you.
        assert_eq!(deliver(&mut s, 1, TextMessage { pings: vec![me], ..message(2) }), SOUND);
        // One channel can have it the other way.
        s.change_notify(1, Some(3), Change::IgnoreMass(Some(false)));
        assert_eq!(deliver(&mut s, 1, mass(3, MassMention::Everyone)), SOUND);
        // With All messages it's one like any other.
        s.change_notify(1, Some(2), Change::Level(Some(Level::All)));
        assert_eq!(deliver(&mut s, 1, everyone()), SOUND);
        // The other server isn't ignoring any.
        assert_eq!(deliver(&mut s, 2, everyone()), SOUND);
        assert_eq!(commands.chimes(), 6);
    }

    /// They can't ping anyone, whatever they write.
    #[test]
    fn webhooks_and_apps_alert_as_ordinary_messages() {
        let (mut s, mut commands) = app();
        let from = |author: &str| TextMessage {
            author_uid: author.into(),
            author_nickname: "Campfire".into(),
            body: "@everyone @me look".into(),
            ..message(2)
        };
        for author in ["webhook.1", "app.1"] {
            assert!(fireside_proto::integration::author_kind(author).is_some());
            for (level, alert) in [(Level::All, SOUND), (Level::Mentions, None), (Level::Nothing, None)] {
                s.change_notify(1, Some(2), Change::Level(Some(level)));
                assert_eq!(deliver(&mut s, 1, from(author)), alert, "{author}, {level:?}");
            }
        }
        assert_eq!(commands.chimes(), 2);
        assert_eq!((s.servers[0].reads.unread(2), s.servers[0].reads.mentions(2)), (6, 0));
    }

    #[test]
    fn a_temporary_mute_runs_out() {
        let (mut s, _commands) = app();
        s.change_notify(1, Some(2), Change::Level(Some(Level::All)));
        s.change_notify(1, None, Change::ForAWhile(Level::Nothing, 60));
        let m = at_me(&s, 2);
        assert_eq!(deliver(&mut s, 1, m), None, "a muted server covers channels with their own level");
        run_out(&mut s, 0, None);
        assert_eq!(deliver(&mut s, 1, message(2)), SOUND, "the channel's own level is back");
        assert_eq!(deliver(&mut s, 1, message(3)), None, "and the default for the rest");
        s.change_notify(1, Some(2), Change::ForAWhile(Level::Nothing, 0));
        assert_eq!(deliver(&mut s, 1, message(2)), None);
        s.change_notify(1, Some(2), Change::EndTemporary);
        assert_eq!(deliver(&mut s, 1, message(2)), SOUND);
        s.change_notify(1, Some(2), Change::Reset);
        assert_eq!(deliver(&mut s, 1, message(2)), None);
    }

    #[test]
    fn your_own_settings_still_decide_how() {
        let (mut s, mut commands) = app();
        s.change_notify(1, None, Change::Level(Some(Level::All)));
        s.window_focus(false);
        let alert = |sound, flash| Some(Alert { sound, flash });
        assert_eq!(deliver(&mut s, 1, message(1)), alert(true, true), "the open channel, in the background");
        s.settings.self_deaf = true;
        assert_eq!(deliver(&mut s, 1, message(1)), alert(false, true));
        s.settings.self_deaf = false;
        s.held_deaf = true;
        assert_eq!(deliver(&mut s, 1, message(1)), alert(false, true));
        s.held_deaf = false;
        s.settings.mention_sound = false;
        assert_eq!(deliver(&mut s, 1, message(1)), alert(false, true));
        s.settings.mention_flash = false;
        assert_eq!(deliver(&mut s, 1, message(1)), alert(false, false));
        (s.settings.mention_sound, s.settings.mention_flash) = (true, true);
        assert_eq!(commands.chimes(), 1);

        // Do Not Disturb on one server doesn't quiet another where you aren't.
        let mut me = user(1, &s.me.uid);
        me.presence = Presence::DoNotDisturb;
        on(&mut s, 1, ServerEvent::Message(ServerMsg::UserUpdated(me)));
        let direct = at_me(&s, 2);
        assert_eq!(deliver(&mut s, 1, direct.clone()), alert(false, false));
        assert_eq!(deliver(&mut s, 2, direct.clone()), alert(true, true));
        // One too old to know your status goes by the one you show elsewhere.
        let uid = s.me.uid.clone();
        on(&mut s, 2, connected(&uid, PRESENCE_VERSION - 1));
        assert_eq!(deliver(&mut s, 2, direct), alert(false, false));
        assert_eq!(commands.chimes(), 1);
    }

    #[test]
    fn nothing_alerts_for_what_you_see_wrote_or_missed() {
        let (mut s, mut commands) = app();
        s.change_notify(1, None, Change::Level(Some(Level::All)));
        assert_eq!(deliver(&mut s, 1, message(1)), None, "on screen");
        let mine = TextMessage { author_uid: s.me.uid.clone(), mass: Some(MassMention::Everyone), ..message(2) };
        assert_eq!(deliver(&mut s, 1, mine), None, "from this device or another");
        s.page = Page::Add;
        assert_eq!(deliver(&mut s, 1, message(1)), SOUND, "another page covers it");
        s.select(0);
        commands.chimes();

        // Reconnecting, history and edits say nothing, mentions or not.
        s.notify.sent.clear();
        let direct = at_me(&s, 2);
        on(&mut s, 1, ServerEvent::Disconnected { reason: "connection lost".into() });
        on(&mut s, 1, ServerEvent::Message(ServerMsg::Text(direct.clone())));
        connect(&mut s);
        let history = ServerMsg::History { channel: 2, messages: vec![direct.clone(), message(2)] };
        on(&mut s, 1, ServerEvent::Message(history));
        on(&mut s, 1, ServerEvent::Message(ServerMsg::MessageEdited(direct)));
        assert!(s.notify.sent.is_empty());
        assert_eq!(commands.chimes(), 0);
        // And what's set still applies after it.
        assert_eq!(deliver(&mut s, 1, message(2)), SOUND);
    }

    /// What the server counted in `channel`: `latest`, how far you've read, and what's after that.
    fn counted(channel: ChannelId, latest: i64, read: i64, unread: u32, mentions: u32) -> ChannelRead {
        ChannelRead { channel, latest, read, first_unread: (unread > 0).then_some(read + 1), unread, mentions }
    }

    #[test]
    fn a_muted_channel_counts_and_is_read_like_any_other() {
        let (mut s, mut commands) = app();
        let read = |s: &State, channel| (s.servers[0].reads.unread(channel), s.servers[0].reads.mentions(channel));
        let state = ServerMsg::ReadState(vec![counted(1, 0, 0, 0, 0), counted(2, 0, 0, 0, 0), counted(3, 0, 0, 0, 0)]);
        on(&mut s, 1, ServerEvent::Message(state));
        s.change_notify(1, Some(2), Change::Level(Some(Level::Nothing)));
        for m in [message(2), at_me(&s, 2), at_role(2), mass(2, MassMention::Everyone)] {
            assert_eq!(deliver(&mut s, 1, m.clone()), None);
            // The same in one that isn't muted.
            deliver(&mut s, 1, TextMessage { channel: 3, ..m });
        }
        assert_eq!(read(&s, 2), (4, 3));
        assert_eq!(read(&s, 2), read(&s, 3));
        assert_eq!(s.servers[0].ping_total(), 6, "the badge has both");
        // Muting and unmuting leave what's counted, and tell the server nothing.
        commands.sent();
        s.change_notify(1, None, Change::ForAWhile(Level::Nothing, 60));
        s.change_notify(1, Some(2), Change::Reset);
        assert_eq!((read(&s, 2), read(&s, 3)), ((4, 3), (4, 3)));
        assert!(commands.sent().is_empty());
        // Reading it while muted is reading it.
        s.change_notify(1, Some(2), Change::Level(Some(Level::Nothing)));
        s.mark_all_read(0, Some(2));
        assert_eq!((read(&s, 2), read(&s, 3)), ((0, 0), (4, 3)));
        assert!(matches!(&commands.sent()[..], [ClientMsg::MarkRead { channels }] if channels[0].0 == 2));
    }

    #[test]
    fn the_channel_list_the_server_list_and_the_taskbar_agree_whatever_is_muted() {
        let (mut s, _commands) = app();
        let agree = |s: &State, expected: u32| {
            for server in &s.servers {
                let channels: u32 = server.channels.iter().map(|c| server.reads.mentions(c.id)).sum();
                assert_eq!(server.ping_total(), channels);
            }
            assert_eq!(s.servers.iter().map(Server::ping_total).sum::<u32>(), expected);
            assert_eq!(crate::state::BADGE.get(), expected);
        };
        s.change_notify(1, Some(2), Change::Level(Some(Level::Nothing)));
        s.change_notify(2, None, Change::ForAWhile(Level::Nothing, 60));
        s.change_notify(1, None, Change::IgnoreMass(Some(true)));
        for (server, m) in
            [(1, at_me(&s, 2)), (1, mass(3, MassMention::Everyone)), (2, at_role(1)), (2, mass(2, MassMention::Here))]
        {
            assert_eq!(deliver(&mut s, server, m), None);
        }
        agree(&s, 4);
        // Counts restored as you come back, in a muted channel and in one that isn't.
        on(&mut s, 1, ServerEvent::Disconnected { reason: "connection lost".into() });
        agree(&s, 4);
        connect(&mut s);
        let base = 1_000_000;
        let state = ServerMsg::ReadState(vec![counted(2, base, 0, 30, 6), counted(3, base, 0, 8, 3)]);
        on(&mut s, 1, ServerEvent::Message(state));
        on(&mut s, 2, ServerEvent::Message(ServerMsg::ReadState(vec![counted(1, base, 0, 1, 1)])));
        // Server 2 hasn't counted channel 2 again, so that one stands.
        agree(&s, 11);
        assert!(s.notify.sent.is_empty());
        s.change_notify(2, None, Change::EndTemporary);
        s.change_notify(1, Some(2), Change::Reset);
        agree(&s, 11);
        s.mark_all_read(0, None);
        agree(&s, 2);
        s.remove_server(2);
        agree(&s, 0);
    }

    #[test]
    fn a_muted_channel_keeps_its_read_position_when_the_connection_goes() {
        // The same with and without a mute.
        let run = |muted: bool| {
            let (mut s, mut commands) = app();
            if muted {
                s.change_notify(1, None, Change::ForAWhile(Level::Nothing, 60));
                s.change_notify(1, Some(1), Change::Level(Some(Level::Nothing)));
            }
            let base = 1_000_000;
            let state = |read, unread| ServerMsg::ReadState(vec![counted(1, base, read, unread, 0)]);
            on(&mut s, 1, ServerEvent::Message(state(base, 0)));
            let messages = vec![TextMessage { id: base, ..message(1) }];
            on(&mut s, 1, ServerEvent::Message(ServerMsg::History { channel: 1, messages }));
            commands.sent();
            // Read in front of you. The first is reported at once, the others are waiting.
            for id in 1..=3 {
                deliver(&mut s, 1, TextMessage { id: base + id, ..message(1) });
            }
            assert_eq!(s.servers[0].reads.unread(1), 0);
            on(&mut s, 1, ServerEvent::Disconnected { reason: "connection lost".into() });
            connect(&mut s);
            // It only heard of the first.
            on(&mut s, 1, ServerEvent::Message(ServerMsg::ReadState(vec![counted(1, base + 3, base + 1, 2, 0)])));
            s.flush_reads();
            let marks = commands.sent().into_iter().filter_map(|m| match m {
                ClientMsg::MarkRead { channels } => Some(channels),
                _ => None,
            });
            (s.servers[0].reads.unread(1), marks.flatten().collect::<Vec<_>>())
        };
        let muted = run(true);
        assert_eq!(muted, run(false));
        assert_eq!((muted.0, muted.1.last()), (0, Some(&(1, 1_000_003))));
    }

    #[test]
    fn a_mute_set_with_the_clock_ahead_doesnt_last_for_years() {
        let home = std::env::temp_dir().join(format!("fireside-notify-clock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let me = Identity::generate("me").unwrap();
        let (mut s, _commands) = app_as(&me, Some(home.clone()));
        s.change_notify(1, None, Change::ForAWhile(Level::Nothing, 60));
        let year = 365 * 24 * 60 * MINUTE_MS;
        let bookmark = s.servers[0].bookmark.clone();
        s.notify.rules.edit(&bookmark, None, 0, |r| {
            let t = r.temporary.as_mut().unwrap();
            (t.from, t.until) = (t.from + year, t.until.map(|until| until + year));
        });
        s.save_notifications();
        let lasts = |s: &State| {
            let left = s.notify_level(&s.servers[0], None, now_ms()).until.expect("muted") - now_ms();
            assert!((59 * MINUTE_MS..=60 * MINUTE_MS).contains(&left), "{left}");
        };
        // Noticed as a message arrives, and after a restart.
        let (restarted, _commands) = app_as(&me, Some(home.clone()));
        lasts(&restarted);
        let m = at_me(&s, 2);
        assert_eq!(deliver(&mut s, 1, m), None);
        lasts(&s);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_mute_ends_on_time_when_the_clock_is_set_back() {
        let (mut s, _commands) = app();
        s.change_notify(1, None, Change::ForAWhile(Level::Nothing, 10));
        // As if it had been set for an hour, 50 minutes ago, and the clock then set back by 45.
        let bookmark = s.servers[0].bookmark.clone();
        s.notify.rules.edit(&bookmark, None, 0, |r| {
            let t = r.temporary.as_mut().unwrap();
            (t.from, t.until) = (t.from - 5 * MINUTE_MS, t.until.map(|until| until + 45 * MINUTE_MS));
        });
        let m = at_me(&s, 2);
        assert_eq!(deliver(&mut s, 1, m), None);
        let left = s.notify_level(&s.servers[0], None, now_ms()).until.expect("muted") - now_ms();
        assert!((9 * MINUTE_MS..=10 * MINUTE_MS).contains(&left), "{left}");
        assert!(!s.notify_clock(), "nothing more to change");
    }

    /// An identity's settings file, in a home of its own, with a level and a mute in it.
    fn saved(name: &str) -> (Identity, PathBuf, PathBuf) {
        let home = std::env::temp_dir().join(format!("fireside-notify-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let me = Identity::generate("me").unwrap();
        let (mut s, _commands) = app_as(&me, Some(home.clone()));
        assert_eq!(s.error, None, "having none yet isn't a failure");
        s.change_notify(1, None, Change::Level(Some(Level::All)));
        s.change_notify(2, None, Change::ForAWhile(Level::Nothing, 60));
        let file = s.notifications_file().unwrap();
        assert!(file.exists() && s.error.is_none());
        (me, home, file)
    }

    #[test]
    fn a_damaged_file_is_kept_when_you_change_something() {
        let (me, home, file) = saved("damaged");
        for (n, text) in [(1, "[[server]]\nid = 1\naddr"), (2, "")] {
            let text = format!("{text}\u{fffd} not toml");
            std::fs::write(&file, &text).unwrap();
            let (mut s, _commands) = app_as(&me, Some(home.clone()));
            assert!(s.error.take().unwrap().contains("damaged"), "you're told");
            // Nothing is written until you change something.
            let m = at_me(&s, 2);
            assert_eq!(deliver(&mut s, 1, m), SOUND);
            s.notify_clock();
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
            s.change_notify(1, None, Change::Level(Some(Level::Nothing)));
            s.change_notify(1, Some(2), Change::Level(Some(Level::All)));
            assert_eq!(s.error, None);
            assert_eq!(std::fs::read_to_string(file.with_extension(format!("damaged-{n}"))).unwrap(), text);
            let (s, _commands) = app_as(&me, Some(home.clone()));
            assert_eq!(s.error, None);
            assert_eq!(s.notify_level(&s.servers[0], None, now_ms()).level, Level::Nothing);
            assert_eq!(s.notify_level(&s.servers[0], Some(2), now_ms()).level, Level::All);
        }
        let first = std::fs::read_to_string(file.with_extension("damaged-1")).unwrap();
        assert!(first.starts_with("[[server]]"), "the second didn't take its place");
        assert!(!file.with_extension("damaged-3").exists());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_file_that_cant_be_read_for_now_is_left_alone() {
        let (me, home, file) = saved("unreadable");
        // Something else in its place can't be read either, on any system.
        let real = file.with_extension("real");
        let lock = || {
            std::fs::rename(&file, &real).unwrap();
            std::fs::create_dir(&file).unwrap();
        };
        let unlock = || {
            std::fs::remove_dir(&file).unwrap();
            std::fs::rename(&real, &file).unwrap();
        };
        let before = std::fs::read(&file).unwrap();
        lock();
        let (mut s, _commands) = app_as(&me, Some(home.clone()));
        assert!(s.error.take().unwrap().contains("Couldn't load"));
        // Neither a message nor a change writes anything, and the change says why it wasn't made.
        assert_eq!(deliver(&mut s, 1, message(2)), None);
        assert_eq!(s.error, None, "told once");
        s.change_notify(1, None, Change::Level(Some(Level::Nothing)));
        assert!(s.error.take().unwrap().contains("can't be changed"));
        assert_eq!(s.notify_level(&s.servers[0], None, now_ms()).source, Source::Default);
        unlock();
        assert_eq!(std::fs::read(&file).unwrap(), before);
        // It can be read again by the next message, or the next change, which adds to it.
        assert_eq!(deliver(&mut s, 1, message(2)), SOUND);
        lock();
        let (mut s, _commands) = app_as(&me, Some(home.clone()));
        unlock();
        s.change_notify(1, Some(2), Change::Level(Some(Level::Nothing)));
        let (s, _commands) = app_as(&me, Some(home.clone()));
        let level = |server: usize, channel| s.notify_level(&s.servers[server], channel, now_ms());
        assert_eq!((level(0, None).level, level(0, Some(2)).level), (Level::All, Level::Nothing));
        assert_eq!(level(1, None).source, Source::ServerTemporary);
        let files = std::fs::read_dir(file.parent().unwrap()).unwrap().count();
        assert_eq!(files, 1, "nothing was set aside");
        // It turns out to be damaged as you change something.
        lock();
        let (mut s, _commands) = app_as(&me, Some(home.clone()));
        unlock();
        std::fs::write(&file, "damaged").unwrap();
        s.change_notify(1, None, Change::Level(Some(Level::All)));
        assert!(s.error.unwrap().contains("are damaged"));
        assert_eq!(std::fs::read(file.with_extension("damaged-1")).unwrap(), b"damaged");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn opening_another_servers_settings_doesnt_read_its_chat() {
        let (mut s, mut commands) = app();
        // The other server's open channel has its history here, and more came since.
        let first = message(1);
        on(&mut s, 2, ServerEvent::Message(ServerMsg::ReadState(vec![counted(1, first.id, first.id, 0, 0)])));
        on(&mut s, 2, ServerEvent::Message(ServerMsg::History { channel: 1, messages: vec![first] }));
        for m in [message(1), at_me(&s, 1)] {
            deliver(&mut s, 2, m);
        }
        let counts = |s: &State| (s.servers[1].reads.unread(1), s.servers[1].reads.mentions(1));
        assert_eq!(counts(&s), (2, 1));
        commands.sent();
        s.notify_pick(2, None, "notify/settings");
        assert_eq!((s.selected, &s.page), (Some(1), &Page::ServerSettings(ServerTab::Notifications)));
        s.flush_reads();
        assert_eq!(counts(&s), (2, 1));
        assert!(!commands.sent().iter().any(|m| matches!(m, ClientMsg::MarkRead { .. })));
        // Closing them shows the chat, and that reads it.
        s.close_settings();
        assert_eq!(counts(&s), (0, 0));
        // One that hasn't loaded its chat asks for it, so it's there by then.
        s.servers[0].messages.clear();
        commands.sent();
        s.notify_pick(1, None, "notify/settings");
        assert!(matches!(commands.sent()[..], [ClientMsg::FetchHistory { channel: 1 }]));
    }

    #[test]
    fn another_identity_doesnt_see_what_the_last_one_could() {
        let (a, b) = (Identity::generate("a").unwrap(), Identity::generate("b").unwrap());
        let (mut s, _commands) = app_as(&a, None);
        s.select_text_channel(2);
        s.draft = rune::TextEdit::new("only for this channel");
        s.servers[0].notice = Some("#c4 was removed, or you can no longer see it.".into());
        s.apply(Event::Identity(summary_of(&b)));
        s.apply(Event::IdentitySwitched);
        let empty = |s: &State| {
            s.servers
                .iter()
                .all(|sv| sv.channels.is_empty() && sv.roles.is_empty() && sv.users.is_empty() && sv.info.is_none())
        };
        assert!(empty(&s) && s.servers[0].notice.is_none());
        assert_eq!(s.servers[0].status, Status::Connecting);
        on(&mut s, 1, ServerEvent::Disconnected { reason: "you're banned here".into() });
        assert!(empty(&s));
        // Every page there still draws without them.
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 1400.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.update(|s, _| s.select(0));
        rt.frame(0.0);
        rt.update(|s, _| s.open_server_settings(ServerTab::Notifications));
        rt.frame(0.0);
        assert!(rt.find("notifications/status").is_some() && rt.find("notifications/row-2").is_none());
        let mut s = rt.state;
        // It gets in after all, but not to that channel. What was written there doesn't move to
        // another, and its name isn't given away.
        let mut back = connected(&b.uid().to_string(), fireside_proto::PROTOCOL_VERSION);
        if let ServerEvent::Connected { channels, .. } = &mut back {
            channels.retain(|c| c.id != 2);
        }
        on(&mut s, 1, back);
        assert_eq!((s.servers[0].text_channel, s.draft.text.as_str()), (Some(1), ""));
        let notice = s.servers[0].notice.as_deref().unwrap();
        assert!(notice.contains("was cleared") && !notice.contains("c2"), "{notice}");
        // One it can see too stays open.
        s.select_text_channel(3);
        s.draft = rune::TextEdit::new("hello");
        s.apply(Event::IdentitySwitched);
        connect(&mut s);
        assert_eq!((s.servers[0].text_channel, s.draft.text.as_str()), (Some(3), "hello"));
    }

    #[test]
    fn another_identity_doesnt_get_the_last_ones_role_edits() {
        let (a, b) = (Identity::generate("a").unwrap(), Identity::generate("b").unwrap());
        let (mut s, _commands) = app_as(&a, None);
        let own = |s: &mut State| {
            let uid = Some(s.me.uid.clone());
            on(s, 1, ServerEvent::Message(ServerMsg::ServerOwner { uid }));
            s.open_server_settings(ServerTab::Roles);
            s.select_role(ROLE);
        };
        let form = |s: &State| s.server_form.as_ref().and_then(|f| f.role.as_ref()).map(|r| (r.id, r.dirty()));
        own(&mut s);
        // One change on its way, another not saved, and a dialog about it open.
        s.toggle_role_permission(Permissions::SEND_MESSAGES);
        s.save_role();
        s.toggle_role_permission(Permissions::MANAGE_ROLES);
        s.open_channel_dialog(crate::channel_admin::DialogKind::DeleteRole(ROLE));
        assert!(s.servers[0].role_save.is_some() && form(&s) == Some((ROLE, true)));
        s.apply(Event::Identity(summary_of(&b)));
        s.apply(Event::IdentitySwitched);
        assert!(s.servers[0].role_save.is_none() && s.servers[0].owner.is_none());
        assert!(s.server_form.is_none() && s.channel_dialog.open.is_none());
        assert_eq!(s.page, Page::Server);
        // It owns the server too, and finds the role as the server has it.
        connect(&mut s);
        own(&mut s);
        assert_eq!(form(&s), Some((ROLE, false)));
        assert_eq!(s.server_form.as_ref().unwrap().role.as_ref().unwrap().permissions, Permissions::NONE);
    }

    #[test]
    fn late_events_for_the_old_identity_change_nothing() {
        let (a, b) = (Identity::generate("a").unwrap(), Identity::generate("b").unwrap());
        let (mut s, _commands) = app_as(&a, None);
        s.apply(Event::Identity(summary_of(&b)));
        s.apply(Event::IdentitySwitched);
        let ServerEvent::Connected { channels, users, .. } = connected(&a.uid().to_string(), 1) else { panic!() };
        let member = fireside_proto::Member {
            uid: "them".into(),
            nickname: "them".into(),
            avatar: None,
            roles: vec![],
            first_seen: 0,
            last_seen: 0,
            banned: false,
            security_level: 8,
            joined_via: Default::default(),
        };
        let app_key = fireside_proto::gifs::AppKey("k".repeat(64));
        for msg in [
            ServerMsg::ChannelsUpdated(channels),
            ServerMsg::History { channel: 1, messages: vec![message(1)] },
            ServerMsg::Text(message(2)),
            ServerMsg::UserJoined(users[1].clone()),
            ServerMsg::Members(vec![member]),
            ServerMsg::UserUnknown { uid: "them".into() },
            ServerMsg::GifSearch(fireside_proto::gifs::GifSearch { app_key, content_filter: None }),
            ServerMsg::Kicked { reason: "bye".into(), banned: true },
        ] {
            on(&mut s, 1, ServerEvent::Message(msg));
        }
        on(&mut s, 1, ServerEvent::Speaking { session: 2, speaking: true });
        let server = &s.servers[0];
        assert_eq!(server.status, Status::Connecting);
        assert!(server.channels.is_empty() && server.messages.is_empty() && server.users.is_empty());
        assert!(server.members.is_none() && server.speaking.is_empty() && !server.reads.any_unread());
        assert!(s.known_users.is_empty() && s.gifs.offers.is_empty());
        // The kick was the old one's, so the new one goes on trying, and gets in.
        on(&mut s, 1, ServerEvent::Disconnected { reason: "connection lost".into() });
        assert!(s.servers[0].retry.seconds_left(now_ms()).is_some());
        connect(&mut s);
        assert_eq!(s.servers[0].status, Status::Online);
        let m = at_me(&s, 2);
        assert_eq!(deliver(&mut s, 1, m), SOUND);
        // Its own kick counts.
        on(&mut s, 1, ServerEvent::Message(ServerMsg::Kicked { reason: "bye".into(), banned: false }));
        on(&mut s, 1, ServerEvent::Disconnected { reason: "connection lost".into() });
        assert_eq!(s.servers[0].removed, Some(Removed::new(false, "bye")));
        assert_eq!(s.servers[0].retry.seconds_left(now_ms()), None);
        // So does being refused, which comes before there's a session.
        s.connect(0);
        assert_eq!((&s.servers[0].status, s.servers[0].session), (&Status::Connecting, None));
        on(&mut s, 1, ServerEvent::Rejected(fireside_proto::RejectReason::Banned { reason: "spam".into() }));
        assert_eq!(s.servers[0].removed, Some(Removed::new(true, "spam")));
    }

    #[test]
    fn opening_anything_that_shows_the_settings_tries_to_read_them_again() {
        let (me, home, file) = saved("reopened");
        let real = file.with_extension("real");
        type Open = fn(&mut Runtime<State>);
        let ways: [(&str, Open); 5] = [
            ("the page", |rt| rt.update(|s, _| s.open_server_settings(ServerTab::Notifications))),
            ("the bell", |rt| rt.click("chat/notifications")),
            ("for a while", |rt| rt.update(|s, tx| s.open_for_a_while_menu("x".into(), tx))),
            ("a server", |rt| right_click(rt, "rail/server-2")),
            ("a channel", |rt| right_click(rt, "channel-2")),
        ];
        for (what, open) in ways {
            std::fs::rename(&file, &real).unwrap();
            std::fs::create_dir(&file).unwrap();
            let (mut s, _commands) = app_as(&me, Some(home.clone()));
            s.error = None;
            let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 1400.0), Env::new(true, 1.0));
            rt.frame(0.0);
            let muted = |rt: &Runtime<State>| {
                rt.state.notify_level(&rt.state.servers[1], None, now_ms()).source == Source::ServerTemporary
            };
            open(&mut rt);
            rt.frame(0.0);
            assert!(!muted(&rt) && rt.state.error.is_none(), "{what}: still can't be read");
            std::fs::remove_dir(&file).unwrap();
            std::fs::rename(&real, &file).unwrap();
            let _ = rt.resolve_popup(None);
            open(&mut rt);
            rt.frame(0.0);
            assert!(muted(&rt), "{what}");
            if what == "a server" {
                let menu = rt.popup_menu().unwrap();
                assert_eq!(menu.find("notify/end").unwrap().title(), "Unmute (1 h left)");
            }
        }
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_damaged_file_you_removed_yourself_doesnt_stop_saving() {
        let (me, home, file) = saved("removed");
        std::fs::write(&file, "damaged").unwrap();
        let (mut s, _commands) = app_as(&me, Some(home.clone()));
        assert!(s.error.take().unwrap().contains("damaged"));
        std::fs::remove_file(&file).unwrap();
        s.change_notify(1, None, Change::Level(Some(Level::Nothing)));
        assert_eq!(s.error, None);
        let (s, _commands) = app_as(&me, Some(home.clone()));
        assert_eq!(s.notify_level(&s.servers[0], None, now_ms()).level, Level::Nothing);
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn catching_up_never_alerts() {
        let (mut s, mut commands) = app();
        s.change_notify(1, None, Change::Level(Some(Level::All)));
        s.window_focus(false);
        commands.chimes();
        let base = 1_000_000;
        // First with nothing asked for, then with the list open on each of its tabs.
        for step in 0..3 {
            match step {
                1 => s.toggle_mentions(),
                2 => s.set_mentions_unread(true),
                _ => {}
            }
            // The answer to what was just asked.
            let messages = vec![at_me(&s, 2), mass(3, MassMention::Everyone)];
            let mentions = ServerMsg::Mentions { id: s.mentions.asked, messages, next: None };
            for msg in [
                ServerMsg::ReadState(vec![counted(1, base, 0, 7, 2), counted(2, base, 0, 90, 5)]),
                mentions,
                ServerMsg::History { channel: 2, messages: vec![at_me(&s, 2)] },
                // Read elsewhere, then more missed.
                ServerMsg::ReadState(vec![counted(2, base, base, 0, 0)]),
                ServerMsg::ReadState(vec![counted(2, base + 9, base, 9, 9)]),
            ] {
                on(&mut s, 1, ServerEvent::Message(msg));
            }
            assert_eq!((s.servers[0].reads.unread(2), s.servers[0].reads.mentions(2)), (9, 9));
            assert_eq!(s.mentions.list.is_some(), step > 0);
        }
        // Coming back to more than before.
        on(&mut s, 1, ServerEvent::Disconnected { reason: "connection lost".into() });
        connect(&mut s);
        on(&mut s, 1, ServerEvent::Message(ServerMsg::ReadState(vec![counted(2, base + 50, base, 50, 20)])));
        assert_eq!(s.servers[0].reads.mentions(2), 20);
        assert!(s.notify.sent.is_empty());
        assert_eq!(commands.chimes(), 0);
        // One that arrives now does.
        assert_eq!(
            deliver(&mut s, 1, TextMessage { id: base + 51, ..message(2) }),
            Some(Alert { sound: true, flash: true })
        );
    }

    #[test]
    fn switching_identity_leaves_nothing_read_or_set() {
        let (a, b) = (Identity::generate("a").unwrap(), Identity::generate("b").unwrap());
        let home = std::env::temp_dir().join(format!("fireside-notify-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (mut s, mut commands) = app_as(&a, Some(home.clone()));
        let base = 1_000_000;
        let caught_up = |s: &mut State, read, unread, mentions| {
            for server in [1, 2] {
                let state = vec![counted(1, base, read, unread, mentions), counted(2, base, read, unread, mentions)];
                on(s, server, ServerEvent::Message(ServerMsg::ReadState(state)));
            }
        };
        caught_up(&mut s, 10, 5, 2);
        s.change_notify(1, None, Change::Level(Some(Level::All)));
        s.change_notify(2, Some(2), Change::Level(Some(Level::Nothing)));
        // Read, with some of it still to be reported.
        let history = |id| ServerMsg::History { channel: 1, messages: vec![TextMessage { id, ..message(1) }] };
        on(&mut s, 1, ServerEvent::Message(history(base)));
        deliver(&mut s, 1, TextMessage { id: base + 1, ..message(1) });
        let m = TextMessage { id: base + 2, ..at_me(&s, 1) };
        deliver(&mut s, 1, m);
        let told = commands.sent().into_iter().filter_map(|m| match m {
            ClientMsg::MarkRead { channels } => Some(channels),
            _ => None,
        });
        assert_eq!(told.flatten().last(), Some((1, base)), "the last two are waiting their turn");

        s.apply(Event::Identity(summary_of(&b)));
        // Between the two the old identity's counts are still here, and nothing alerts by them.
        assert_eq!(
            deliver(&mut s, 1, TextMessage { id: base + 3, pings: vec![b.uid().to_string()], ..message(2) }),
            None
        );
        s.apply(Event::IdentitySwitched);
        for server in &s.servers {
            assert!(!server.reads.any_unread() && server.ping_total() == 0);
            assert_eq!(s.notify_level(server, None, now_ms()).source, Source::Default);
            assert_eq!(s.notify_level(server, Some(2), now_ms()).source, Source::Default);
        }
        connect(&mut s);
        let marked = |sent: Vec<ClientMsg>| sent.iter().any(|m| matches!(m, ClientMsg::MarkRead { .. }));
        caught_up(&mut s, 0, 40, 8);
        assert!(!marked(commands.sent()), "what the old one read isn't reported for the new one");
        assert_eq!((s.servers[0].reads.unread(1), s.servers[0].reads.mentions(1)), (40, 8));
        assert_eq!((s.servers[1].reads.unread(2), s.servers[1].reads.mentions(2)), (40, 8));
        assert_eq!(deliver(&mut s, 1, TextMessage { id: base + 4, ..message(2) }), None, "back to mentions only");
        let m = TextMessage { id: base + 4, ..at_me(&s, 2) };
        assert_eq!(deliver(&mut s, 2, m), SOUND, "and not muted");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn a_channel_behind_the_call_alerts() {
        let (mut s, _commands) = app();
        s.change_notify(1, None, Change::Level(Some(Level::All)));
        assert_eq!(deliver(&mut s, 1, message(1)), None);
        let mut me = user(1, &s.me.uid);
        me.voice_channel = Some(3);
        on(&mut s, 1, ServerEvent::Message(ServerMsg::UserUpdated(me)));
        assert_eq!(deliver(&mut s, 1, message(1)), None, "in a call, with the chat still on screen");
        s.video.call_open = Some(1);
        assert_eq!(deliver(&mut s, 1, message(1)), SOUND);
    }

    #[test]
    fn each_identity_has_its_own_settings_and_they_last() {
        let home = std::env::temp_dir().join(format!("fireside-notify-identities-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let (a, b) = (Identity::generate("a").unwrap(), Identity::generate("b").unwrap());
        let (mut s, _commands) = app_as(&a, Some(home.clone()));
        s.change_notify(1, Some(2), Change::Level(Some(Level::All)));
        s.change_notify(2, None, Change::ForAWhile(Level::Nothing, 60));

        // The other identity starts from the default, and a late message for the old one is
        // nobody's.
        s.apply(Event::Identity(summary_of(&b)));
        let late = TextMessage { pings: vec![a.uid().to_string()], ..message(2) };
        assert_eq!(deliver(&mut s, 1, late), None);
        connect(&mut s);
        assert_eq!(deliver(&mut s, 1, message(2)), None);
        let m = at_me(&s, 2);
        assert_eq!(deliver(&mut s, 2, m), SOUND);
        s.change_notify(1, Some(2), Change::Level(Some(Level::Nothing)));
        // A new nickname isn't a new identity.
        s.apply(Event::Identity(IdentitySummary { nickname: "bee".into(), ..summary_of(&b) }));
        let m = at_me(&s, 2);
        assert_eq!(deliver(&mut s, 1, m), None);

        // After a restart each still has its own.
        let (mut s, _commands) = app_as(&a, Some(home.clone()));
        assert_eq!(deliver(&mut s, 1, message(2)), SOUND);
        let m = at_me(&s, 2);
        assert_eq!(deliver(&mut s, 2, m), None, "still muted");
        let (mut s, _commands) = app_as(&b, Some(home.clone()));
        let m = at_me(&s, 2);
        assert_eq!(deliver(&mut s, 1, m), None);

        // Leaving a server forgets it for both; joining it again starts over.
        s.remove_server(1);
        for me in [&a, &b] {
            let (mut s, _commands) = app_as(me, Some(home.clone()));
            assert_eq!(deliver(&mut s, 1, message(2)), None);
            let m = at_me(&s, 2);
            assert_eq!(deliver(&mut s, 1, m), SOUND);
        }
        let (s, _commands) = app_as(&a, Some(home.clone()));
        assert_eq!(s.notify_level(&s.servers[1], None, now_ms()).level, Level::Nothing, "the other server's stay");
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn a_learned_certificate_ties_the_settings_to_it() {
        let (mut s, _commands) = app();
        s.servers[0].bookmark.fingerprint = None;
        s.change_notify(1, None, Change::Level(Some(Level::All)));
        on(&mut s, 1, ServerEvent::FingerprintLearned("new".into()));
        assert_eq!(deliver(&mut s, 1, message(2)), SOUND);
        s.servers[0].bookmark.fingerprint = Some("reinstalled".into());
        assert_eq!(deliver(&mut s, 1, message(2)), None);
    }

    #[test]
    fn time_left_is_rounded_up_and_refreshed_as_it_changes() {
        assert_eq!(time_left(1, 0), "1 min");
        assert_eq!(time_left(15 * MINUTE_MS, 0), "15 min");
        assert_eq!(time_left(15 * MINUTE_MS, 1), "15 min");
        assert_eq!(time_left(60 * MINUTE_MS, 0), "1 h");
        assert_eq!(time_left(125 * MINUTE_MS - 5, 0), "2 h 5 min");
        for (until, now) in [(15 * MINUTE_MS, 0), (15 * MINUTE_MS, 1), (90_000, 0), (5, 0), (MINUTE_MS, 0)] {
            let next = next_change(until, now);
            assert!(now < next && next <= until);
            assert_eq!(time_left(until, next - 1), time_left(until, now));
            assert!(next == until || time_left(until, next) != time_left(until, now));
        }
    }

    fn runtime(scene: fn(&mut State)) -> Runtime<State> {
        let mut s = crate::offline_state();
        scene(&mut s);
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 1400.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    fn pick(rt: &mut Runtime<State>, id: &str) {
        assert!(rt.popup_menu().expect("a menu opens").find(id).is_some_and(|i| i.is_enabled()), "{id}");
        rt.resolve_popup(Some(id)).unwrap();
        rt.frame(0.0);
    }

    fn right_click(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt.find(key).expect(key);
        rt.secondary_down(x, y);
        rt.secondary_up(x, y);
        rt.frame(0.0);
    }

    fn level_of(rt: &Runtime<State>, channel: Option<ChannelId>) -> Effective {
        rt.state.notify_level(&rt.state.servers[0], channel, now_ms())
    }

    #[test]
    fn mute_and_unmute_from_the_menus() {
        let mut rt = runtime(crate::demo);
        // A channel, from the sidebar.
        right_click(&mut rt, "channel-2");
        assert!(rt.popup_menu().unwrap().find("notify/end").is_none(), "nothing to unmute");
        pick(&mut rt, "notify/for/nothing/60");
        let e = level_of(&rt, Some(2));
        assert_eq!((e.level, e.source), (Level::Nothing, Source::ChannelTemporary));
        assert!((59 * MINUTE_MS..=60 * MINUTE_MS).contains(&(e.until.unwrap() - now_ms())));
        assert_eq!(level_of(&rt, Some(1)).level, Level::Mentions);
        right_click(&mut rt, "channel-2");
        assert_eq!(rt.popup_menu().unwrap().find("notify/end").unwrap().title(), "Unmute (1 h left)");
        pick(&mut rt, "notify/end");
        assert_eq!(level_of(&rt, Some(2)).source, Source::Default);
        // The open one, from the bell.
        let open = rt.state.servers[0].text_channel;
        rt.click("chat/notifications");
        pick(&mut rt, "notify/level/all");
        assert_eq!(level_of(&rt, open).level, Level::All);
        // A whole server, from the rail, and back from one of its channels.
        right_click(&mut rt, "rail/server-1");
        pick(&mut rt, "notify/for/nothing/0");
        assert_eq!(level_of(&rt, open).source, Source::ServerTemporary);
        rt.click("chat/notifications");
        pick(&mut rt, "notify/end-server");
        assert_eq!(level_of(&rt, open).source, Source::Channel);
        rt.click("chat/notifications");
        pick(&mut rt, "notify/level/inherit");
        assert_eq!(level_of(&rt, open).source, Source::Default);
        // The menu leads to the page, on the server it was opened for.
        right_click(&mut rt, "rail/server-3");
        pick(&mut rt, "notify/settings");
        assert_eq!(rt.state.current().map(|s| s.bookmark.id), Some(3));
        assert_eq!(rt.state.page, Page::ServerSettings(ServerTab::Notifications));
    }

    /// The rest of the header is `ui::mentions`'s test.
    #[test]
    fn the_bell_has_room_in_the_header_or_leaves_it() {
        fn mentions(s: &mut State) {
            crate::notifications_catch_up(s);
            s.toggle_mentions();
        }
        // The smallest window there is, and one with room for everything.
        for (width, scene, shown) in [
            (940.0, crate::notifications_catch_up as fn(&mut State), true),
            (940.0, mentions, false),
            (1240.0, crate::notifications_catch_up, true),
            (1240.0, mentions, true),
        ] {
            let mut s = crate::offline_state();
            scene(&mut s);
            s.servers[0].channels.iter_mut().find(|c| c.id == 1).unwrap().name = "a-rather-long-channel-name".into();
            let mut rt = Runtime::new(s, crate::ui::view, (width, 560.0), Env::new(true, 1.0));
            rt.frame(0.0);
            let bell = rt.find("chat/notifications").map(|(x, _)| x);
            assert_eq!(bell.is_some(), shown, "in {width}");
            if let Some(x) = bell {
                let search = rt.find("chat/search").unwrap().0;
                assert!(x - 16.0 >= 320.0 && x + 32.0 <= search, "at {x} in {width}, search at {search}");
            }
            // It's in the channel's menu either way.
            right_click(&mut rt, "channel-1");
            assert!(rt.popup_menu().unwrap().find("notify/end").is_some());
        }
    }

    #[test]
    fn every_menu_id_does_something() {
        let mut s = crate::offline_state();
        crate::notifications_muted(&mut s);
        fn ids(menu: &PopupMenu, out: &mut Vec<String>) {
            for entry in menu.entries() {
                match entry {
                    rune::PopupEntry::Item(item) => out.push(item.id().to_owned()),
                    rune::PopupEntry::Submenu { menu, .. } => ids(menu, out),
                    _ => {}
                }
            }
        }
        for channel in [None, Some(2)] {
            let mut all = Vec::new();
            ids(&s.notify_menu(&s.servers[0], channel), &mut all);
            assert!(all.len() > 20);
            for id in all {
                let id = id.strip_prefix(MENU).unwrap();
                assert!(["settings", "end-server"].contains(&id) || parse_change(id).is_some(), "{id}");
            }
        }
    }

    /// A voice channel on the first server, whose chat has notification settings of its own.
    const LOUNGE: ChannelId = 4;

    /// The first server comes back on protocol `version`, with a voice channel.
    fn with_lounge(s: &mut State, version: u32) {
        let mut event = connected(&s.me.uid.clone(), version);
        let ServerEvent::Connected { channels, .. } = &mut event else { unreachable!() };
        channels.push(Channel { id: LOUNGE, name: "Lounge".into(), kind: ChannelKind::Voice, ..channels[0].clone() });
        on(s, 1, ServerEvent::Disconnected { reason: "lost".into() });
        on(s, 1, event);
    }

    fn view(s: State) -> Runtime<State> {
        let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 1400.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    #[test]
    fn a_voice_channels_chat_alerts_as_its_settings_say() {
        let (mut s, mut commands) = app();
        with_lounge(&mut s, VOICE_CHAT_SINCE);
        assert_eq!(deliver(&mut s, 1, message(LOUNGE)), None);
        let m = at_me(&s, LOUNGE);
        assert_eq!(deliver(&mut s, 1, m), SOUND, "mentions do by default");
        // The server's setting goes for it too.
        s.change_notify(1, None, Change::Level(Some(Level::All)));
        assert_eq!(deliver(&mut s, 1, message(LOUNGE)), SOUND);
        // Its own comes first. What was missed is counted all the same.
        s.change_notify(1, Some(LOUNGE), Change::Level(Some(Level::Mentions)));
        assert_eq!(deliver(&mut s, 1, message(LOUNGE)), None);
        s.change_notify(1, Some(LOUNGE), Change::ForAWhile(Level::Nothing, 60));
        let m = at_me(&s, LOUNGE);
        assert_eq!(deliver(&mut s, 1, m), None);
        assert_eq!((s.servers[0].reads.unread(LOUNGE), s.servers[0].reads.mentions(LOUNGE)), (5, 2));
        assert_eq!(deliver(&mut s, 1, message(2)), SOUND, "the others aren't muted");
        run_out(&mut s, 0, Some(LOUNGE));
        let m = at_me(&s, LOUNGE);
        assert_eq!(deliver(&mut s, 1, m), SOUND);
        assert_eq!(commands.chimes(), 4);
    }

    #[test]
    fn muting_a_voice_channels_chat_leaves_the_call_alone() {
        let (mut s, mut commands) = app();
        with_lounge(&mut s, VOICE_CHAT_SINCE);
        s.toggle_voice(LOUNGE);
        assert!(commands.sent().iter().any(|m| matches!(m, ClientMsg::JoinVoice { channel: LOUNGE })));
        let mut me = user(1, &s.me.uid);
        me.voice_channel = Some(LOUNGE);
        on(&mut s, 1, ServerEvent::Message(ServerMsg::UserUpdated(me)));
        while (commands.0)().is_some() {}
        let voice = |s: &State| (s.settings.self_mute, s.settings.self_deaf, s.settings.output_volume);
        let before = voice(&s);
        s.change_notify(1, Some(LOUNGE), Change::ForAWhile(Level::Nothing, 0));
        // The core, which plays the call and its join and leave sounds, isn't told anything.
        assert!((commands.0)().is_none());
        assert_eq!(voice(&s), before);
        assert_eq!(s.servers[0].my_voice_channel(), Some(LOUNGE));
    }

    #[test]
    fn a_voice_channels_chat_is_set_from_its_menu_bell_and_the_page() {
        let (mut s, _commands) = app();
        with_lounge(&mut s, VOICE_CHAT_SINCE);
        s.select_text_channel(LOUNGE);
        let mut rt = view(s);
        right_click(&mut rt, "channel-4");
        let titles = |menu: &PopupMenu| -> Vec<String> {
            let submenu = |e: &rune::PopupEntry| match e {
                rune::PopupEntry::Submenu { title, .. } => Some(title.clone()),
                _ => None,
            };
            menu.entries().iter().filter_map(submenu).collect()
        };
        assert_eq!(titles(rt.popup_menu().unwrap()), ["Notifications"]);
        let menu = rt.state.notify_menu(&rt.state.servers[0], Some(LOUNGE));
        assert!(titles(&menu).contains(&"Mute chat".to_owned()), "not the call");
        pick(&mut rt, "notify/for/nothing/60");
        let e = level_of(&rt, Some(LOUNGE));
        assert_eq!((e.level, e.source), (Level::Nothing, Source::ChannelTemporary));
        assert_eq!(level_of(&rt, Some(1)).level, Level::Mentions);
        // The bell over its chat.
        rt.click("chat/notifications");
        pick(&mut rt, "notify/end");
        assert_eq!(level_of(&rt, Some(LOUNGE)).source, Source::Default);
        rt.click("chat/notifications");
        pick(&mut rt, "notify/level/all");
        // The page lists it, with what's set.
        rt.click("chat/notifications");
        pick(&mut rt, "notify/settings");
        assert!(rt.find("notifications/row-4").is_some());
        rt.click("notifications/reset-4");
        rt.frame(0.0);
        assert_eq!(level_of(&rt, Some(LOUNGE)).source, Source::Default);
    }

    /// Before voice channels had chats.
    #[test]
    fn an_older_server_offers_nothing_for_voice_channels_and_keeps_whats_set() {
        let (mut s, _commands) = app();
        with_lounge(&mut s, VOICE_CHAT_SINCE);
        s.change_notify(1, Some(LOUNGE), Change::Level(Some(Level::All)));
        with_lounge(&mut s, VOICE_CHAT_SINCE - 1);
        assert!(s.notify_unlisted(&s.servers[0]).is_empty(), "it's there, so it isn't offered for clearing");
        let mut rt = view(s);
        right_click(&mut rt, "channel-4");
        assert!(rt.popup_menu().unwrap().find("notify/settings").is_none());
        let _ = rt.resolve_popup(None);
        rt.update(|s, _| s.open_server_settings(ServerTab::Notifications));
        rt.frame(0.0);
        assert!(rt.find("notifications/row-1").is_some() && rt.find("notifications/row-4").is_none());
        // The server is updated.
        rt.update(|s, _| with_lounge(s, VOICE_CHAT_SINCE));
        rt.frame(0.0);
        assert_eq!(deliver(&mut rt.state, 1, message(LOUNGE)), SOUND);
        rt.update(|s, _| s.open_server_settings(ServerTab::Notifications));
        rt.frame(0.0);
        assert!(rt.find("notifications/reset-4").is_some());
    }

    #[test]
    fn a_muted_chat_shows_on_its_voice_channel_and_beside_the_call() {
        for width in [940.0, 1240.0] {
            let mut s = crate::offline_state();
            crate::voice_chat::scenes::muted(&mut s);
            assert!(s.call_chat_open());
            // Next to the title and slow mode, in the narrowest pane there is.
            s.servers[0].channels.iter_mut().find(|c| c.id == 3).unwrap().slow_mode_secs = 30;
            let mut rt = Runtime::new(s, crate::ui::view, (width, 560.0), Env::new(true, 1.0));
            rt.frame(0.0);
            let x = |rt: &Runtime<State>, key: &str| rt.find(key).unwrap_or_else(|| panic!("{key} in {width}")).0;
            let (bell, close) = (x(&rt, "chat/notifications"), x(&rt, "chat/close"));
            assert!(bell < x(&rt, "chat/search") && close + 16.0 <= width, "{bell} and {close} in {width}");
            let pane = 2.0 * x(&rt, "chat/header") - width;
            assert!(bell - 16.0 >= pane + 60.0, "over the title in {width}");
            rt.click("chat/notifications");
            pick(&mut rt, "notify/end");
            assert_eq!(level_of(&rt, Some(3)).source, Source::Default);
        }
    }

    #[test]
    fn the_settings_page_changes_and_resets() {
        let mut rt = runtime(crate::notifications_muted);
        assert!(!rt.state.servers[0].can(Permissions::EDIT_SERVER), "an ordinary member");
        rt.click("notifications/end");
        rt.frame(0.0);
        assert_eq!(level_of(&rt, None).source, Source::Default);
        assert_eq!(level_of(&rt, Some(2)).source, Source::ChannelTemporary);
        rt.click("notifications/level-All");
        rt.frame(0.0);
        assert_eq!(level_of(&rt, Some(1)).level, Level::All);
        rt.click("notifications/menu");
        pick(&mut rt, "notify/for/mentions/15");
        assert_eq!(level_of(&rt, Some(1)).source, Source::ServerTemporary);
        rt.click("notifications/ignore-mass");
        rt.frame(0.0);
        assert!(!level_of(&rt, None).ignore_mass);
        rt.click("notifications/reset-7");
        rt.frame(0.0);
        assert_eq!(level_of(&rt, Some(7)).source, Source::ServerTemporary);
        rt.click("notifications/channel-6");
        pick(&mut rt, "notify/mass/ignore");
        assert!(level_of(&rt, Some(6)).ignore_mass && !level_of(&rt, Some(1)).ignore_mass);
        rt.click("notifications/reset");
        rt.frame(0.0);
        assert_eq!(level_of(&rt, None).source, Source::Default);
        assert_eq!(level_of(&rt, Some(2)).source, Source::ChannelTemporary, "channels keep theirs");
    }

    #[test]
    fn settings_on_channels_that_are_gone_can_be_cleared() {
        let mut rt = runtime(crate::notifications_channels);
        assert_eq!(rt.state.notify_unlisted(&rt.state.servers[0]), [98, 99]);
        // Not while it isn't connected, when none are listed or they may be out of date.
        let channels = rt.state.servers[0].channels.clone();
        for (status, listed) in [(Status::Connecting, true), (Status::Failed("no".into()), false)] {
            let channels = if listed { channels.clone() } else { Vec::new() };
            rt.update(|s, _| (s.servers[0].status, s.servers[0].channels) = (status, channels));
            rt.frame(0.0);
            assert!(rt.find("notifications/clear-unlisted").is_none());
        }
        rt.update(|s, _| (s.servers[0].status, s.servers[0].channels) = (Status::Online, channels));
        rt.frame(0.0);
        let saves = rt.state.notify.saves;
        rt.click("notifications/clear-unlisted");
        rt.frame(0.0);
        assert_eq!(rt.state.notify.saves, saves + 1, "in one go");
        assert!(rt.state.notify_unlisted(&rt.state.servers[0]).is_empty());
        assert_eq!(level_of(&rt, Some(1)).source, Source::Channel);
        // They can go when you can't see any channel at all.
        rt.update(|s, _| s.servers[0].channels.clear());
        rt.frame(0.0);
        rt.click("notifications/clear-unlisted");
        rt.frame(0.0);
        assert_eq!(level_of(&rt, Some(1)).source, Source::ServerTemporary);
    }

    #[test]
    fn the_page_says_what_comes_after_the_servers_mute() {
        let (mut s, _commands) = app();
        let why = |s: &State| {
            let (server, now) = (&s.servers[0], now_ms());
            s.notify_why(server, 2, &s.notify_level(server, Some(2), now), now)
        };
        s.change_notify(1, None, Change::ForAWhile(Level::Nothing, 60));
        assert_eq!(why(&s), "The whole server is muted");
        s.change_notify(1, Some(2), Change::Level(Some(Level::All)));
        assert_eq!(why(&s), "The whole server is muted · then All messages");
        s.change_notify(1, Some(2), Change::ForAWhile(Level::Nothing, 15));
        assert_eq!(why(&s), "The whole server is muted · then All messages", "its own is over by then");
        s.change_notify(1, Some(2), Change::ForAWhile(Level::Nothing, 180));
        assert_eq!(why(&s), "The whole server is muted · then Muted");
        s.change_notify(1, Some(2), Change::ForAWhile(Level::Mentions, 0));
        assert_eq!(why(&s), "The whole server is muted · then Only @mentions");
    }

    /// The whole path, against a real server: two people's cores sign in and one writes to the
    /// other, whose events drive this app. Its commands go on to its core except the chime,
    /// which is counted, so nothing plays. Needs `FIRESIDE_TEST_INVITE`, an invite to a scratch
    /// server whose key grants a role that may use `@everyone`.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    #[ignore = "needs a scratch server"]
    fn alerts_from_a_live_server() {
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        use fireside_core::{CoreConfig, invite};

        let link = std::env::var("FIRESIDE_TEST_INVITE").expect("FIRESIDE_TEST_INVITE");
        let invite = invite::parse(&link).unwrap();
        let home = std::env::temp_dir().join(format!("fireside-notify-live-{}", std::process::id()));
        let start = |name: &str| {
            let identity = Identity::generate(name).unwrap();
            let (tx, rx) = mpsc::channel();
            let paths = Paths { dir: home.join(name) };
            fireside_core::store::save_identity(&identity, &paths.identity()).unwrap();
            let config = CoreConfig {
                identity: identity.clone(),
                paths: paths.clone(),
                auto_update_check: false,
                self_mute: true,
                self_deaf: true,
                audio: Default::default(),
            };
            let core = fireside_core::start(config, move |e| drop(tx.send(e)));
            (identity, paths, core, rx)
        };
        let connect = |key: Option<String>| Command::Connect {
            server: 1,
            address: invite.address.clone(),
            fingerprint: invite.fingerprint.clone(),
            privilege_key: key,
        };
        let deadline = || Instant::now() + Duration::from_secs(15);

        let (_, _, sender, from_sender) = start("sender");
        sender.send(connect(invite.privilege_key.clone()));
        let (me, paths, core, events) = start("receiver");
        let saved = Bookmark {
            id: 1,
            name: "live".into(),
            address: invite.address.clone(),
            fingerprint: invite.fingerprint.clone(),
        };
        let (handle, mut commands) = CoreHandle::detached();
        let mut s = State::new(summary_of(&me), vec![saved], Settings::default(), Some(handle), None, None);
        s.identities.paths = Some(paths);
        s.load_notifications();
        s.connect(0);
        type Pump<'a> = dyn FnMut(&mut State, &dyn Fn(&State) -> bool) -> usize + 'a;
        // Runs the app on its core's events until `until`, and says how many chimes it asked for.
        let mut pump = |s: &mut State, until: &dyn Fn(&State) -> bool| {
            let end = deadline();
            let mut chimes = 0;
            loop {
                while let Ok(command) = commands.try_recv() {
                    match command {
                        Command::PlayMentionCue => chimes += 1,
                        command => core.send(command),
                    }
                }
                if until(s) {
                    return chimes;
                }
                assert!(Instant::now() < end, "timed out");
                if let Ok(event) = events.recv_timeout(Duration::from_millis(50)) {
                    s.apply(event);
                }
            }
        };
        let end = deadline();
        loop {
            assert!(Instant::now() < end, "the sender never connected");
            let event = from_sender.recv_timeout(Duration::from_millis(100));
            if matches!(event, Ok(Event::Server { event: ServerEvent::Connected { .. }, .. })) {
                break;
            }
        }
        // Signed in, with the open channel's history here.
        pump(&mut s, &|s| s.servers[0].text_channel.is_some_and(|c| s.servers[0].messages.contains_key(&c)));
        let channel = s.servers[0].text_channel.unwrap();
        s.window_focus(false);

        let uid = me.uid().to_string();
        // Not the same text as an earlier run left in the history.
        let run = std::process::id();
        let mut sent = 0;
        // Sends a message, waits for it to arrive, and checks how many chimes it asked for.
        let mut say = |s: &mut State, pump: &mut Pump, body: &str, at_me: bool, expected: usize| {
            sent += 1;
            let body = format!("{body} #{run}-{sent}");
            let msg = ClientMsg::SendText {
                channel,
                body: body.clone(),
                pings: if at_me { vec![uid.clone()] } else { vec![] },
                role_pings: vec![],
                reply_to: None,
                attachments: vec![],
            };
            sender.send(Command::Send { server: 1, msg });
            let chimes = pump(s, &|s| s.servers[0].messages[&channel].iter().any(|m| m.body == body));
            let level = summary(&s.notify_level(&s.servers[0], Some(channel), now_ms()), now_ms());
            println!("{body:<32} {level:<24} chimes: {chimes}");
            assert_eq!(chimes, expected, "{body}");
        };
        say(&mut s, &mut pump, "hello", false, 0);
        say(&mut s, &mut pump, "@receiver hello", true, 1);
        say(&mut s, &mut pump, "@everyone hello", false, 1);
        s.change_notify(1, None, Change::IgnoreMass(Some(true)));
        say(&mut s, &mut pump, "@everyone ignored", false, 0);
        say(&mut s, &mut pump, "@everyone and @receiver", true, 1);
        s.change_notify(1, None, Change::Level(Some(Level::All)));
        say(&mut s, &mut pump, "all messages", false, 1);
        s.change_notify(1, Some(channel), Change::ForAWhile(Level::Nothing, 60));
        say(&mut s, &mut pump, "@receiver while muted", true, 0);
        assert_eq!(s.servers[0].reads.mentions(channel), 5, "every mention is counted, muted or not");
        run_out(&mut s, 0, Some(channel));
        say(&mut s, &mut pump, "after the mute ran out", false, 1);
        s.settings.self_deaf = true;
        say(&mut s, &mut pump, "@receiver while deafened", true, 0);
        s.settings.self_deaf = false;
        s.set_presence(Presence::DoNotDisturb);
        pump(&mut s, &|s| s.do_not_disturb(0));
        say(&mut s, &mut pump, "@receiver on Do Not Disturb", true, 0);
        let _ = std::fs::remove_dir_all(&home);
    }
}
