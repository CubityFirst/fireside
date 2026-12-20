//! App state and how core events change it. No drawing here.

use std::collections::HashMap;
use std::path::PathBuf;

use fireside_core::store::{self, Bookmark};
use fireside_core::{Command, CoreHandle, Event, IdentitySummary, ServerEvent, UpdateEvent, invite};
use fireside_proto::{
    Channel, ChannelId, ChannelKind, ClientMsg, ServerInfo, ServerMsg, SessionId, TextMessage, UserInfo,
};
use rune::TextEdit;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Offline,
    Connecting,
    Online,
    Failed(String),
}

pub struct Server {
    pub bookmark: Bookmark,
    /// Privilege key from the invite, redeemed on the next connect.
    pub pending_key: Option<String>,
    pub status: Status,
    pub info: Option<ServerInfo>,
    pub session: Option<SessionId>,
    pub groups: Vec<String>,
    pub channels: Vec<Channel>,
    pub users: Vec<UserInfo>,
    pub messages: HashMap<ChannelId, Vec<TextMessage>>,
    pub text_channel: Option<ChannelId>,
    /// Last non-fatal error from the server.
    pub notice: Option<String>,
}

impl Server {
    pub fn new(bookmark: Bookmark) -> Self {
        Self {
            bookmark,
            pending_key: None,
            status: Status::Offline,
            info: None,
            session: None,
            groups: Vec::new(),
            channels: Vec::new(),
            users: Vec::new(),
            messages: HashMap::new(),
            text_channel: None,
            notice: None,
        }
    }

    pub fn me(&self) -> Option<&UserInfo> {
        let session = self.session?;
        self.users.iter().find(|u| u.session == session)
    }

    pub fn my_voice_channel(&self) -> Option<ChannelId> {
        self.me().and_then(|u| u.voice_channel)
    }

    pub fn channel(&self, id: ChannelId) -> Option<&Channel> {
        self.channels.iter().find(|c| c.id == id)
    }
}

pub struct State {
    pub me: IdentitySummary,
    pub improving: bool,
    pub servers: Vec<Server>,
    pub selected: Option<usize>,
    pub adding: bool,
    pub add_input: TextEdit,
    pub add_error: Option<String>,
    pub draft: TextEdit,
    /// `None` in headless scenes, where nothing touches the network or disk.
    pub core: Option<CoreHandle>,
    pub servers_path: Option<PathBuf>,
    /// Latest self-update status; `None` until a check runs.
    pub update: Option<UpdateEvent>,
}

impl State {
    pub fn new(
        me: IdentitySummary,
        bookmarks: Vec<Bookmark>,
        core: Option<CoreHandle>,
        servers_path: Option<PathBuf>,
    ) -> Self {
        let servers: Vec<Server> = bookmarks.into_iter().map(Server::new).collect();
        Self {
            me,
            improving: false,
            selected: if servers.is_empty() { None } else { Some(0) },
            adding: servers.is_empty(),
            servers,
            add_input: TextEdit::new(""),
            add_error: None,
            draft: TextEdit::new(""),
            core,
            servers_path,
            update: None,
        }
    }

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

    pub fn command(&self, command: Command) {
        if let Some(core) = &self.core {
            core.send(command);
        }
    }

    pub fn current(&self) -> Option<&Server> {
        if self.adding { None } else { self.selected.and_then(|i| self.servers.get(i)) }
    }

    fn save_bookmarks(&self) {
        let Some(path) = &self.servers_path else { return };
        let bookmarks: Vec<Bookmark> = self.servers.iter().map(|s| s.bookmark.clone()).collect();
        if let Err(e) = store::save_bookmarks(path, &bookmarks) {
            tracing::error!("saving servers: {e:#}");
        }
    }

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

    pub fn select(&mut self, index: usize) {
        self.selected = Some(index);
        self.adding = false;
        self.request_history();
    }

    pub fn open_add(&mut self) {
        self.adding = true;
        self.add_error = None;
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
        let id = self.servers.iter().map(|s| s.bookmark.id).max().unwrap_or(0) + 1;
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

    pub fn remove_current(&mut self) {
        let Some(i) = self.selected else { return };
        if i >= self.servers.len() {
            return;
        }
        let server = self.servers.remove(i);
        self.command(Command::Disconnect { server: server.bookmark.id });
        self.save_bookmarks();
        if self.servers.is_empty() {
            self.selected = None;
            self.adding = true;
        } else {
            self.selected = Some(i.min(self.servers.len() - 1));
        }
    }

    pub fn select_text_channel(&mut self, channel: ChannelId) {
        let Some(server) = self.selected.and_then(|i| self.servers.get_mut(i)) else { return };
        server.text_channel = Some(channel);
        self.request_history();
    }

    fn request_history(&self) {
        let Some(server) = self.current() else { return };
        if let (Status::Online, Some(channel)) = (&server.status, server.text_channel)
            && !server.messages.contains_key(&channel)
        {
            self.command(Command::Send { server: server.bookmark.id, msg: ClientMsg::FetchHistory { channel } });
        }
    }

    /// Joins a voice channel, or leaves it if already there.
    pub fn toggle_voice(&mut self, channel: ChannelId) {
        let Some(server) = self.current() else { return };
        let msg = if server.my_voice_channel() == Some(channel) {
            ClientMsg::LeaveVoice
        } else {
            ClientMsg::JoinVoice { channel }
        };
        self.command(Command::Send { server: server.bookmark.id, msg });
    }

    pub fn leave_voice(&mut self) {
        let Some(server) = self.current() else { return };
        self.command(Command::Send { server: server.bookmark.id, msg: ClientMsg::LeaveVoice });
    }

    pub fn send_draft(&mut self) {
        let body = self.draft.text.trim().to_owned();
        if body.is_empty() {
            return;
        }
        let Some(server) = self.current() else { return };
        let (Status::Online, Some(channel)) = (&server.status, server.text_channel) else { return };
        self.command(Command::Send { server: server.bookmark.id, msg: ClientMsg::SendText { channel, body } });
        self.draft.clear();
    }

    pub fn improve_identity(&mut self) {
        if !self.improving {
            self.improving = true;
            self.command(Command::ImproveIdentity { target: self.me.security_level.saturating_add(2) });
        }
    }

    pub fn apply(&mut self, event: Event) {
        match event {
            Event::Identity(me) => {
                self.me = me;
                self.improving = false;
            }
            Event::Server { server, event } => {
                let Some(index) = self.servers.iter().position(|s| s.bookmark.id == server) else { return };
                self.apply_server(index, event);
            }
            Event::Update(event) => self.update = Some(event),
            _ => {}
        }
    }

    fn apply_server(&mut self, index: usize, event: ServerEvent) {
        let mut save = false;
        let mut fetch = false;
        {
            let s = &mut self.servers[index];
            match event {
                ServerEvent::Connecting => s.status = Status::Connecting,
                ServerEvent::Connected { session, info, groups, channels, users } => {
                    if s.bookmark.name != info.name {
                        s.bookmark.name = info.name.clone();
                        save = true;
                    }
                    s.status = Status::Online;
                    s.session = Some(session);
                    s.info = Some(info);
                    s.groups = groups;
                    s.users = users;
                    s.messages.clear();
                    let keep = s.text_channel.filter(|id| channels.iter().any(|c| c.id == *id));
                    s.text_channel =
                        keep.or_else(|| channels.iter().find(|c| c.kind == ChannelKind::Text).map(|c| c.id));
                    s.channels = channels;
                    s.notice = None;
                    fetch = true;
                }
                ServerEvent::FingerprintLearned(fp) => {
                    s.bookmark.fingerprint = Some(fp);
                    save = true;
                }
                ServerEvent::Message(msg) => match msg {
                    ServerMsg::UserJoined(user) => {
                        s.users.retain(|u| u.session != user.session);
                        s.users.push(user);
                    }
                    ServerMsg::UserLeft { session } => s.users.retain(|u| u.session != session),
                    ServerMsg::UserUpdated(user) => {
                        if let Some(u) = s.users.iter_mut().find(|u| u.session == user.session) {
                            *u = user;
                        }
                    }
                    ServerMsg::Text(message) => {
                        if let Some(list) = s.messages.get_mut(&message.channel) {
                            list.push(message);
                        }
                    }
                    ServerMsg::History { channel, messages } => {
                        s.messages.insert(channel, messages);
                    }
                    ServerMsg::Error { message } => s.notice = Some(message),
                    _ => {}
                },
                ServerEvent::Speaking { .. } => {}
                ServerEvent::Rejected(reason) => s.status = Status::Failed(reason.to_string()),
                ServerEvent::Disconnected { reason } => {
                    if !matches!(s.status, Status::Failed(_)) {
                        s.status = if reason == "disconnected" { Status::Offline } else { Status::Failed(reason) };
                    }
                    s.session = None;
                    s.users.clear();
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
