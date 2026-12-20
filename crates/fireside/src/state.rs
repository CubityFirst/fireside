//! App state and how core events and user actions change it. No drawing here.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use fireside_core::store::{self, Bookmark, LocalUser, Settings, VoiceMode};
use fireside_core::{
    Command, CoreHandle, Event, IdentitySummary, ImproveEvent, ServerEvent, UpdateEvent, VoiceStats, invite,
};
use fireside_proto::{
    AdminAction, Category, CategoryId, Channel, ChannelId, ChannelKind, ClientMsg, ImageHash, ServerInfo, ServerMsg,
    SessionId, TextMessage, UserInfo, VoiceSettings,
};
use rune::{
    AppHandle, FileDialogOptions, GlobalShortcutEvent, ImageCache, Key, KeyEvent, PointerPress, PopupItem, PopupMenu,
    Shortcut, ShortcutId, ShortcutPhase, TextEdit, Tx,
};

use crate::channel_admin::{ChannelDialog, Dragged, DropSlot};
use crate::keybinds::{self, Action, key_label};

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
    /// Per-server options that only affect this client.
    Local,
}

pub struct Server {
    pub bookmark: Bookmark,
    /// Privilege key from the invite, redeemed on the next connect.
    pub pending_key: Option<String>,
    pub status: Status,
    pub info: Option<ServerInfo>,
    /// This device's session.
    pub session: Option<SessionId>,
    pub channels: Vec<Channel>,
    pub categories: Vec<Category>,
    /// Categories folded shut in the sidebar, on this device only.
    pub collapsed: HashSet<CategoryId>,
    /// Every session, one per device: someone connected from their phone and their PC is here
    /// twice. Lists of people use [`Server::people`].
    pub users: Vec<UserInfo>,
    pub messages: HashMap<ChannelId, Vec<TextMessage>>,
    pub text_channel: Option<ChannelId>,
    /// Sessions transmitting voice right now.
    pub speaking: HashSet<SessionId>,
    /// Last non-fatal error from the server.
    pub notice: Option<String>,
    /// Who's typing in which channel.
    pub typing: crate::typing::Typers,
}

impl Server {
    pub fn new(bookmark: Bookmark) -> Self {
        Self {
            bookmark,
            pending_key: None,
            status: Status::Offline,
            info: None,
            session: None,
            channels: Vec::new(),
            categories: Vec::new(),
            collapsed: HashSet::new(),
            users: Vec::new(),
            messages: HashMap::new(),
            text_channel: None,
            speaking: HashSet::new(),
            notice: None,
            typing: Default::default(),
        }
    }

    pub fn me(&self) -> Option<&UserInfo> {
        let session = self.session?;
        self.users.iter().find(|u| u.session == session)
    }

    pub fn is_admin(&self) -> bool {
        self.me().is_some_and(|u| u.is_admin())
    }

    pub fn my_voice_channel(&self) -> Option<ChannelId> {
        self.me().and_then(|u| u.voice_channel)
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
        let keep =
            self.text_channel.filter(|id| self.channels.iter().any(|c| c.id == *id && c.kind == ChannelKind::Text));
        // Otherwise the first text channel in sidebar order.
        let first = || {
            self.sections().iter().flat_map(|s| s.channels.iter()).find(|c| c.kind == ChannelKind::Text).map(|c| c.id)
        };
        self.text_channel = keep.or_else(first);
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

/// Samples kept for the microphone test graph (about 8 seconds at the engine's ~15 Hz).
pub const MIC_TEST_SAMPLES: usize = 120;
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
    pub draft: TextEdit,
    /// `None` in headless scenes, where nothing touches the network or disk.
    pub core: Option<CoreHandle>,
    pub servers_path: Option<PathBuf>,
    pub settings: Settings,
    pub settings_path: Option<PathBuf>,
    /// Latest self-update status; `None` until a check runs.
    pub update: Option<UpdateEvent>,
    pub image_cache: Option<ImageCache>,
    pub images: HashMap<ImageHash, rune::Image>,
    pub improve: Option<ImproveStatus>,
    /// The local user is transmitting.
    pub local_speaking: bool,
    /// Last app-level error, shown as a dismissible bar.
    pub error: Option<String>,
    pub nick_input: TextEdit,
    pub server_form: Option<ServerForm>,
    /// Input levels (dBFS) while the microphone test runs, oldest first. `None` when not testing.
    pub mic_test: Option<VecDeque<f32>>,
    /// Registers global shortcuts. `None` in headless scenes.
    pub app: Option<AppHandle<State>>,
    shortcuts: Vec<ShortcutId>,
    /// Why a keybind isn't working, shown under it.
    pub keybind_errors: HashMap<Action, String>,
    /// Waiting for a key press to become this keybind.
    pub recording: Option<Action>,
    /// Push to mute / push to deafen held right now.
    pub held_mute: bool,
    pub held_deaf: bool,
    /// The Identity page's copy button was pressed (until you leave the page).
    pub uid_copied: bool,
    /// Audio device names (inputs, outputs), once the engine has listed them.
    pub audio_devices: Option<(Vec<String>, Vec<String>)>,
    /// Latest voice connection numbers and their recent history, while the call stats page is
    /// open.
    pub call_stats: CallStats,
    /// Channel and category dialog, opened from the sidebar's right-click menus.
    pub channel_dialog: ChannelDialog,
    /// Bookmark id of the server whose "Leave server?" confirmation is showing.
    pub confirm_leave: Option<u64>,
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
    /// GIF search: what each server offers, and the open picker.
    pub gifs: crate::ui::gif_picker::GifUi,
    /// Screen sharing: the picker, your share, and the one you watch.
    pub screen: crate::screen_share::ScreenState,
    /// Direct message conversations.
    pub dms: crate::dms::Dms,
    /// The highest server id handed out, so a removed server's id isn't reused.
    last_server_id: u64,
    /// The last typing notice sent: to which server and channel, and when (Unix milliseconds).
    pub typing_sent: Option<((u64, ChannelId), i64)>,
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
            self.history.push_back(StatsSample {
                rtt_ms: now.rtt.as_secs_f32() * 1000.0,
                out_bps: 8.0 * rate(now.udp_sent.bytes, before.udp_sent.bytes),
                in_bps: 8.0 * rate(now.udp_received.bytes, before.udp_received.bytes),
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

/// Seconds between stats snapshots.
pub const STATS_SECS: f32 = 1.0;

/// Shown on a server when joining voice on another device took this one out.
pub const VOICE_MOVED_NOTICE: &str = "You joined voice on another device, so this one left the call.";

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
            draft: TextEdit::new(""),
            core,
            servers_path,
            settings,
            settings_path,
            update: None,
            image_cache: None,
            images: HashMap::new(),
            improve: None,
            local_speaking: false,
            error: None,
            server_form: None,
            mic_test: None,
            app: None,
            shortcuts: Vec::new(),
            keybind_errors: HashMap::new(),
            recording: None,
            held_mute: false,
            held_deaf: false,
            uid_copied: false,
            audio_devices: None,
            call_stats: CallStats::default(),
            channel_dialog: ChannelDialog::default(),
            confirm_leave: None,
            dragging: None,
            drop_slot: None,
            embeds: Default::default(),
            profile_card: None,
            profile_form: Default::default(),
            known_users: HashMap::new(),
            chat: Default::default(),
            slow_mode: Default::default(),
            emoji_admin: Default::default(),
            gifs: Default::default(),
            screen: Default::default(),
            dms: Default::default(),
            last_server_id: 0,
            typing_sent: None,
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

    pub fn image(&self, hash: Option<ImageHash>) -> Option<&rune::Image> {
        hash.and_then(|h| self.images.get(&h))
    }

    fn save_bookmarks(&self) {
        let Some(path) = &self.servers_path else { return };
        let bookmarks: Vec<Bookmark> = self.servers.iter().map(|s| s.bookmark.clone()).collect();
        if let Err(e) = store::save_bookmarks(path, &bookmarks) {
            tracing::error!("saving servers: {e:#}");
        }
    }

    pub(crate) fn save_settings(&self) {
        let Some(path) = &self.settings_path else { return };
        if let Err(e) = self.settings.save(path) {
            tracing::error!("saving settings: {e:#}");
        }
    }

    // -----------------------------------------------------------------------------------------
    // Navigation

    pub fn select(&mut self, index: usize) {
        self.leave_voice_page();
        self.selected = Some(index);
        self.page = Page::Server;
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
        if tab != UserTab::Keybinds {
            self.cancel_keybind_recording();
        }
        if tab == UserTab::Voice {
            self.command(Command::ListAudioDevices);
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
                editing_channel: None,
                channel_name: TextEdit::new(""),
                channel_voice: VoiceSettings::default(),
                new_channel: TextEdit::new(""),
                new_channel_kind: ChannelKind::Voice,
            });
        }
        self.page = Page::ServerSettings(tab);
    }

    /// The server settings form, for text field bindings. Always present while the page shows.
    pub fn form_mut(&mut self) -> &mut ServerForm {
        self.server_form.get_or_insert_with(ServerForm::empty)
    }

    pub fn close_settings(&mut self) {
        self.leave_voice_page();
        self.page = if self.current().is_some() { Page::Server } else { Page::Add };
    }

    // -----------------------------------------------------------------------------------------
    // Servers

    pub fn connect(&mut self, index: usize) {
        let Some(server) = self.servers.get_mut(index) else { return };
        server.status = Status::Connecting;
        let command = Command::Connect {
            server: server.bookmark.id,
            address: server.bookmark.address.clone(),
            fingerprint: server.bookmark.fingerprint.clone(),
            privilege_key: server.pending_key.take(),
        };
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

    /// Handles the "add a server" form.
    pub fn submit_add(&mut self) {
        let invite = match invite::parse(&self.add_input.text) {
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
        // Never reuse a removed server's id: direct messages remember servers by id.
        let now =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        let highest = self.servers.iter().map(|s| s.bookmark.id).max().unwrap_or(0).max(self.last_server_id);
        let id = (highest + 1).max(now);
        self.last_server_id = id;
        let name = invite.address.rsplit_once(':').map_or(invite.address.as_str(), |(h, _)| h).to_owned();
        let mut server = Server::new(Bookmark { id, name, address: invite.address, fingerprint: invite.fingerprint });
        server.pending_key = invite.privilege_key;
        self.servers.push(server);
        self.save_bookmarks();
        let index = self.servers.len() - 1;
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
        self.confirm_leave = None;
        if self.channel_dialog.open.is_some_and(|(server, _)| server == id) {
            self.channel_dialog.open = None;
        }
        if self.profile_card.as_ref().is_some_and(|c| c.server == id) {
            self.profile_card = None;
        }
        self.servers.remove(i);
        self.command(Command::Disconnect { server: id });
        self.save_bookmarks();
        let Some(selected) = self.selected else { return };
        if selected > i {
            self.selected = Some(selected - 1);
        } else if selected == i {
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
    }

    /// Right-click on a server in the rail.
    pub fn server_menu(&mut self, index: usize, at: PointerPress, tx: &mut Tx) {
        let Some(server) = self.servers.get(index) else { return };
        let id = server.bookmark.id;
        let address = server.bookmark.address.clone();
        let menu = PopupMenu::new()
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
                    let tab = if s.servers[i].is_admin() { ServerTab::Overview } else { ServerTab::Local };
                    s.open_server_settings(tab);
                }
                Some("reconnect") => s.connect(i),
                Some("copy-address") => tx.copy(address.clone()),
                Some("leave") => s.ask_leave(id),
                _ => {}
            }
        });
    }

    pub fn select_text_channel(&mut self, channel: ChannelId) {
        let Some(server) = self.current_mut() else { return };
        server.text_channel = Some(channel);
        self.request_history();
        self.restore_refused();
    }

    fn request_history(&self) {
        let Some(server) = self.current() else { return };
        if let (Status::Online, Some(channel)) = (&server.status, server.text_channel)
            && !server.messages.contains_key(&channel)
        {
            self.send(ClientMsg::FetchHistory { channel });
        }
    }

    /// Sends a control message to the selected server.
    fn send(&self, msg: ClientMsg) {
        if let Some(server) = self.current() {
            self.command(Command::Send { server: server.bookmark.id, msg });
        }
    }

    /// Joins a voice channel, or leaves it if already there. Leaves voice on any other server
    /// first: you're in one voice channel at a time.
    pub fn toggle_voice(&mut self, channel: ChannelId) {
        let Some(server) = self.current() else { return };
        if server.my_voice_channel() == Some(channel) {
            self.send(ClientMsg::LeaveVoice);
            return;
        }
        let here = server.bookmark.id;
        for other in self.servers.iter().filter(|s| s.bookmark.id != here && s.my_voice_channel().is_some()) {
            self.command(Command::Send { server: other.bookmark.id, msg: ClientMsg::LeaveVoice });
        }
        self.send(ClientMsg::JoinVoice { channel });
    }

    pub fn leave_voice(&mut self) {
        if let Some(server) = self.voice_server() {
            self.command(Command::Send { server: server.bookmark.id, msg: ClientMsg::LeaveVoice });
        }
    }

    pub fn send_draft(&mut self) {
        // `:fire:` → 🔥 as it's sent (the server's own emoji stay `:name:`); the body stays plain
        // text on the wire.
        let custom = crate::ui::custom_emoji::current(self);
        let body = crate::ui::emoji::replace_shortcodes(self.draft.text.trim(), |name| {
            crate::ui::custom_emoji::find(custom, name).is_some()
        });
        if body.is_empty() {
            return;
        }
        let Some(server) = self.current() else { return };
        let (Status::Online, Some(channel)) = (&server.status, server.text_channel) else { return };
        // Slow mode: Enter does nothing until the countdown ends, and the draft stays.
        if self.slow_mode_wait(crate::slow_mode::now_ms()).is_some() {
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
        self.slow_mode_sent(&body);
        self.send(ClientMsg::SendText { channel, body });
        // Your message ends the indicator others see, so typing again announces itself at once.
        self.typing_sent = None;
        self.draft.clear();
        self.restore_refused();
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

    /// Tells the servers. The microphone test counts as muted, so nobody hears you testing.
    fn send_voice_state(&self) {
        self.command(Command::SetVoiceState {
            self_mute: self.settings.self_mute
                || self.settings.self_deaf
                || self.mic_test.is_some()
                || self.held_mute
                || self.held_deaf,
            self_deaf: self.settings.self_deaf || self.held_deaf,
        });
    }

    pub fn start_mic_test(&mut self) {
        if self.mic_test.is_none() {
            self.mic_test = Some(VecDeque::with_capacity(MIC_TEST_SAMPLES));
            self.send_voice_state();
            self.command(Command::MonitorInputLevel(true));
        }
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
        out += &format!(
            "Remote address: {}\nLocal IP: {}\nPing: {:.0} ms (lowest {:.0} ms)\nCodec: {:?} at {} kbps\n",
            st.remote,
            st.local_ip.map_or("unknown".into(), |ip| ip.to_string()),
            now.rtt_ms,
            st.min_rtt.as_secs_f32() * 1000.0,
            st.codec.codec,
            st.codec.bitrate / 1000,
        );
        out += &format!(
            "Out: {:.0} bps, {:.1} voice packets/s, {:.1}% lost\nIn: {:.0} bps, {:.1} voice packets/s, {:.1}% lost\n",
            now.out_bps, now.out_pps, now.out_loss, now.in_bps, now.in_pps, now.in_loss,
        );
        out += &format!(
            "Voice sent: {} packets, {} bytes\nVoice received: {} packets, {} bytes, {} missing\n",
            st.voice_sent.packets,
            st.voice_sent.bytes,
            st.voice_received.packets,
            st.voice_received.bytes,
            st.voice_lost,
        );
        out += &format!(
            "UDP sent: {} datagrams, {} bytes\nUDP received: {} datagrams, {} bytes\nQUIC packets: {} sent, {} lost\nSend errors: {}\nMTU: {}, congestion window: {} bytes\n",
            st.udp_sent.packets,
            st.udp_sent.bytes,
            st.udp_received.packets,
            st.udp_received.bytes,
            st.quic_sent,
            st.quic_lost,
            st.send_errors,
            st.mtu,
            st.congestion_window,
        );
        out
    }

    pub fn stop_mic_test(&mut self) {
        if self.mic_test.take().is_some() {
            self.command(Command::MonitorInputLevel(false));
            self.send_voice_state();
        }
    }

    /// Sets the voice activity threshold directly (dragging the line in the mic test).
    pub fn set_threshold(&mut self, db: f32) {
        let db = db.clamp(MIC_FLOOR_DB, 0.0).round();
        if db != self.settings.voice_activity_threshold {
            self.settings.voice_activity_threshold = db;
            self.audio_settings_changed();
        }
    }

    /// Saves after a drag ends, rather than on every pointer move.
    pub fn commit_threshold(&mut self) {
        self.save_settings();
    }

    pub fn set_voice_mode(&mut self, mode: VoiceMode) {
        self.settings.voice_mode = mode;
        self.save_settings();
        self.audio_settings_changed();
        self.sync_keybinds();
    }

    pub fn nudge_threshold(&mut self, delta: f32) {
        self.settings.voice_activity_threshold = (self.settings.voice_activity_threshold + delta).clamp(-80.0, 0.0);
        self.save_settings();
        self.audio_settings_changed();
    }

    /// Hands mode, threshold and devices to the audio engine.
    fn audio_settings_changed(&self) {
        self.command(Command::SetAudio {
            mode: self.settings.voice_mode,
            vad_threshold_db: self.settings.voice_activity_threshold,
            input_device: self.settings.input_device.clone(),
            output_device: self.settings.output_device.clone(),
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

    /// Saves after a slider drag ends.
    pub fn commit_volume(&mut self) {
        self.save_settings();
    }

    /// Opens the microphone (`input`) or speaker picker under its dropdown.
    pub fn device_menu(&mut self, input: bool, anchor: &str, tx: &mut Tx) {
        // Refresh for next time: headsets come and go.
        self.command(Command::ListAudioDevices);
        let current = if input { &self.settings.input_device } else { &self.settings.output_device };
        let names: Vec<String> = match &self.audio_devices {
            Some((inputs, outputs)) => if input { inputs } else { outputs }.clone(),
            None => Vec::new(),
        };
        let mut menu =
            PopupMenu::new().item(PopupItem::new("default", default_device_label(input)).checked(current.is_none()));
        if !names.is_empty() {
            menu = menu.separator();
        }
        for (i, name) in names.iter().enumerate() {
            menu = menu.item(PopupItem::new(format!("{i}"), name.clone()).checked(current.as_deref() == Some(name)));
        }
        // A saved device that's unplugged right now stays listed, so it's clear what's chosen.
        if let Some(missing) = current.as_ref().filter(|c| !names.contains(c)) {
            menu = menu.item(PopupItem::new("missing", format!("{missing} (not connected)")).checked(true));
        }
        tx.popup_menu(menu, anchor.to_owned(), move |s: &mut State, pick, _| {
            let device = match pick {
                Some("default") => None,
                Some(i) => match i.parse::<usize>().ok().and_then(|i| names.get(i)) {
                    Some(name) => Some(name.clone()),
                    None => return,
                },
                None => return,
            };
            if input {
                s.settings.input_device = device;
            } else {
                s.settings.output_device = device;
            }
            s.save_settings();
            s.audio_settings_changed();
        });
    }

    // -----------------------------------------------------------------------------------------
    // Keybinds

    /// Registers every bound keybind as a global shortcut, replacing what was registered.
    /// Push to talk only listens in push-to-talk mode, and nothing listens while a new key is
    /// being recorded (it would swallow the key).
    pub fn sync_keybinds(&mut self) {
        let Some(app) = self.app.clone() else { return };
        for id in self.shortcuts.drain(..) {
            let _ = app.unregister_shortcut(id);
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
            let registered = key.parse::<Shortcut>().and_then(|shortcut| {
                shortcut.require_modifier()?;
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
            });
            match registered {
                Ok(id) => self.shortcuts.push(id),
                Err(e) => {
                    self.keybind_errors.insert(action, keybinds::error_message(&key, &e));
                }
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
            if event.is_command('r') && !m.alt {
                self.reload();
                return true;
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

    pub fn pick_avatar(&mut self, tx: &mut Tx) {
        tx.open_file(image_dialog("Choose a profile picture"), |s: &mut State, result, _| {
            if let Some(bytes) = s.read_picked_image(result) {
                s.command(Command::SetAvatar(Some(bytes)));
            }
        });
    }

    pub fn clear_avatar(&mut self) {
        self.command(Command::SetAvatar(None));
    }

    /// Reads and checks a picked image file, reporting problems in the error bar.
    pub(crate) fn read_picked_image(&mut self, result: rune::FileDialogResult) -> Option<Vec<u8>> {
        let path = match result {
            Ok(Some(path)) => path,
            Ok(None) => return None,
            Err(e) => {
                tracing::error!("file dialog failed: {e}");
                self.error = Some("Couldn't open the file picker. Try again, or restart Fireside.".into());
                return None;
            }
        };
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) => {
                self.error = Some(format!("Couldn't read {}: {e}", path.display()));
                return None;
            }
        };
        match fireside_proto::image::validate(&bytes) {
            Ok(_) => Some(bytes),
            Err(why) => {
                self.error = Some(format!("Can't use that picture: {why}."));
                None
            }
        }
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
        if matches!(self.update, Some(UpdateEvent::Available { .. })) {
            self.command(Command::InstallUpdate);
        }
    }

    /// Relaunches into the freshly installed version. Does nothing in headless scenes.
    pub fn restart_for_update(&mut self) {
        if self.core.is_some() && matches!(self.update, Some(UpdateEvent::Installed { .. })) {
            fireside_core::update::restart();
        }
    }

    /// Relaunches the client, as a browser reload would: a fresh process that reconnects to
    /// every server. Does nothing in headless scenes.
    pub fn reload(&mut self) {
        if self.core.is_some() {
            fireside_core::update::restart();
        }
    }

    pub fn update_ready(&self) -> bool {
        matches!(self.update, Some(UpdateEvent::Available { .. } | UpdateEvent::Installed { .. }))
    }

    pub fn set_auto_update(&mut self, on: bool) {
        self.settings.auto_update_check = on;
        self.save_settings();
        self.command(Command::SetAutoUpdateCheck(on));
    }

    // -----------------------------------------------------------------------------------------
    // Server administration

    pub fn admin(&self, action: AdminAction) {
        self.send(ClientMsg::Admin(action));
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
            form.min_level = (form.min_level as i32 + delta).clamp(0, 40) as u8;
        }
    }

    pub fn pick_server_icon(&mut self, tx: &mut Tx) {
        tx.open_file(image_dialog("Choose a server icon"), |s: &mut State, result, _| {
            let Some(bytes) = s.read_picked_image(result) else { return };
            let Ok(hash) = fireside_proto::image::validate(&bytes) else { return };
            if let Some(cache) = &s.image_cache {
                s.images.insert(hash, cache.load(Arc::<[u8]>::from(bytes.as_slice())));
            }
            s.command(Command::StoreImage(bytes));
            if let Some(form) = &mut s.server_form {
                form.icon = Some(hash);
            }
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

    /// Right-click menu on a person: local mute and volume for everyone, moderation for admins.
    pub fn user_menu(&mut self, session: SessionId, at: PointerPress, tx: &mut Tx) {
        let Some(server) = self.current() else { return };
        let Some(user) = server.person_of(session) else { return };
        // Any of your devices: you can't message, mute or kick yourself.
        let is_me = server.is_me(user);
        let session = user.session;
        let local = self.local_user(&user.uid);
        let mut menu = PopupMenu::new();
        if !is_me {
            menu = menu.item(PopupItem::new("message", "Message")).separator();
            menu = menu.item(PopupItem::new("local-mute", "Mute for me").checked(local.muted));
            let volumes = [25, 50, 75, 100, 150, 200].map(|pct| {
                let checked = (local.volume * 100.0).round() as i32 == pct;
                PopupItem::new(format!("volume-{pct}"), format!("{pct}%")).checked(checked)
            });
            menu = menu.submenu("Volume", PopupMenu::new().items(volumes));
        }
        if server.is_admin() && !is_me {
            menu = menu
                .separator()
                .item(PopupItem::new("server-mute", "Server mute").checked(user.voice.server_mute))
                .item(PopupItem::new("server-deaf", "Server deafen").checked(user.voice.server_deaf));
            if user.voice_channel.is_some() {
                menu = menu.item(PopupItem::new("disconnect-voice", "Disconnect from voice"));
            }
            menu = menu
                .separator()
                .item(PopupItem::new("kick", format!("Kick {}", user.nickname)).destructive(true))
                .item(PopupItem::new("ban", format!("Ban {}", user.nickname)).destructive(true));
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
                "kick" => s.admin(AdminAction::Kick { session, reason: String::new() }),
                "ban" => s.admin(AdminAction::Ban { session, reason: String::new() }),
                "copy-uid" => tx.copy(uid.clone()),
                "message" => s.message_user(server_id, uid.clone()),
                other => {
                    if let Some(pct) = other.strip_prefix("volume-").and_then(|p| p.parse::<f32>().ok()) {
                        local.volume = pct / 100.0;
                        s.set_local_user(&uid, local);
                    }
                }
            }
        });
    }

    // -----------------------------------------------------------------------------------------
    // Core events

    pub fn apply(&mut self, event: Event) {
        match event {
            Event::Identity(me) => {
                if !matches!(self.page, Page::UserSettings(_)) {
                    self.nick_input = TextEdit::new(&me.nickname);
                }
                self.me = me;
            }
            Event::Server { server, event } => {
                self.note_known_user(server, &event);
                self.note_gif_offer(server, &event);
                let Some(index) = self.servers.iter().position(|s| s.bookmark.id == server) else { return };
                let scan = crate::ui::embeds::scan_for(&event);
                self.slow_mode_event(index, &event);
                self.apply_server(index, event);
                self.scan_link_images(index, scan);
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
                    self.images.insert(hash, cache.load(bytes));
                }
            }
            Event::Error(message) | Event::AudioError(message) => self.error = Some(message),
            Event::LocalSpeaking(speaking) => self.local_speaking = speaking,
            // Device list and input meter: shown once the voice settings page uses them.
            Event::InputLevel(db) => {
                if let Some(levels) = &mut self.mic_test {
                    if levels.len() == MIC_TEST_SAMPLES {
                        levels.pop_front();
                    }
                    levels.push_back(db.max(MIC_FLOOR_DB));
                }
            }
            Event::AudioDevices { inputs, outputs } => self.audio_devices = Some((inputs, outputs)),
            Event::VoiceStats(stats) => {
                if self.page == Page::CallStats {
                    self.call_stats.push(stats);
                }
            }
            Event::LinkImage { url, result } => self.link_image_ready(url, result),
            Event::Gifs { seq, result, .. } => self.gifs_ready(seq, result),
            event @ (Event::ScreenSources(_)
            | Event::ScreenThumbnail { .. }
            | Event::Sharing(_)
            | Event::ShareEnded { .. }
            | Event::WatchStats { .. }) => self.apply_screen(event),
            Event::Dm(event) => self.apply_dm(event),
        }
    }

    fn apply_server(&mut self, index: usize, event: ServerEvent) {
        let id = self.servers[index].bookmark.id;
        match &event {
            ServerEvent::Message(msg) => self.apply_screen_message(id, msg),
            ServerEvent::Connected { .. } | ServerEvent::Disconnected { .. } => self.screen_disconnected(id),
            _ => {}
        }
        let mut save = false;
        let mut fetch = false;
        {
            let s = &mut self.servers[index];
            match event {
                ServerEvent::Connecting => s.status = Status::Connecting,
                ServerEvent::Connected { session, info, channels, users, categories, .. } => {
                    if s.bookmark.name != info.name {
                        s.bookmark.name = info.name.clone();
                        save = true;
                    }
                    s.status = Status::Online;
                    s.session = Some(session);
                    s.info = Some(info);
                    s.users = users;
                    s.messages.clear();
                    s.speaking.clear();
                    s.typing.clear();
                    s.channels = channels;
                    s.categories = categories;
                    s.fix_text_channel();
                    s.notice = None;
                    fetch = true;
                }
                ServerEvent::FingerprintLearned(fp) => {
                    s.bookmark.fingerprint = Some(fp);
                    save = true;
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
                        s.users.retain(|u| u.session != user.session);
                        s.users.push(user);
                    }
                    ServerMsg::UserLeft { session } => {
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
                        if let Some(u) = s.users.iter_mut().find(|u| u.session == user.session) {
                            *u = user;
                        }
                    }
                    ServerMsg::ServerUpdated(info) => {
                        if s.bookmark.name != info.name {
                            s.bookmark.name = info.name.clone();
                            save = true;
                        }
                        s.info = Some(info);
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
                        s.fix_text_channel();
                        fetch = true;
                    }
                    ServerMsg::Text(message) => {
                        s.typing.posted(message.channel, &message.author_uid, &s.users);
                        if let Some(list) = s.messages.get_mut(&message.channel) {
                            list.push(message);
                        }
                    }
                    ServerMsg::History { channel, messages } => {
                        s.messages.insert(channel, messages);
                    }
                    ServerMsg::Kicked { reason, banned } => {
                        let what = if banned { "Banned" } else { "Kicked" };
                        s.status = Status::Failed(format!("{what}: {reason}"));
                    }
                    // The update taking you out of voice follows; the audio side already knows.
                    ServerMsg::VoiceMovedElsewhere { .. } => {
                        s.notice = Some(VOICE_MOVED_NOTICE.to_owned());
                    }
                    ServerMsg::Error { message } => s.notice = Some(message),
                    // Not your own typing, from this device or another.
                    ServerMsg::Typing { channel, session }
                        if s.session != Some(session) && !s.user(session).is_some_and(|u| s.is_me(u)) =>
                    {
                        s.typing.started(channel, session, crate::slow_mode::now_ms());
                    }
                    _ => {}
                },
                ServerEvent::Rejected(reason) => s.status = Status::Failed(reason.to_string()),
                ServerEvent::Disconnected { reason } => {
                    if !matches!(s.status, Status::Failed(_)) {
                        s.status = if reason == "disconnected" { Status::Offline } else { Status::Failed(reason) };
                    }
                    s.session = None;
                    s.users.clear();
                    s.speaking.clear();
                    s.typing.clear();
                }
            }
        }
        if save {
            self.save_bookmarks();
        }
        if fetch && self.selected == Some(index) {
            self.request_history();
        }
    }
}

fn image_dialog(title: &str) -> FileDialogOptions {
    let mut options = FileDialogOptions::new().filter("Images", &["png", "jpg", "jpeg", "webp", "gif"]);
    options.title = title.to_owned();
    options
}

/// What `None` means for a device setting.
pub fn default_device_label(input: bool) -> &'static str {
    match (input, cfg!(windows)) {
        (true, _) => "Default",
        (false, true) => "Default communications device",
        (false, false) => "Default",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fireside_core::IdentitySummary;

    #[test]
    fn improve_target_stays_above_a_level_past_40() {
        let me = IdentitySummary {
            uid: "me".into(),
            nickname: "me".into(),
            security_level: 45,
            avatar: None,
            profile: Default::default(),
        };
        let mut s = State::new(me, Vec::new(), Settings::default(), None, None, None);
        s.nudge_target_level(1);
        assert_eq!(s.settings.target_security_level, 47);
        s.nudge_target_level(-1);
        assert_eq!(s.settings.target_security_level, 46);
    }
}
