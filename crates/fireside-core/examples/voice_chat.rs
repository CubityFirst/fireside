//! End-to-end check of the text chats in voice channels, on a real server with three identities, one
//! of them on two devices and IRC. No audio: everyone stays muted, with no devices.
//!
//! ```text
//! cargo build -p fireside-server
//! cargo run -p fireside-core --example voice_chat -- target/debug/fireside-server <new scratch dir>
//! ```
//!
//! It runs the server itself, with its data and every identity in the scratch directory, on
//! 127.0.0.1 (UDP port `PORT`, 7941 unless set, and IRC on the two TCP ports after it), and
//! restarts it halfway. Alice is the admin, Bob has a PC and a phone, and Carol is a member. With
//! `OLD_SERVER=<fireside-server from before voice chats>` it also checks what that one refuses.

use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::Instant;

use anyhow::{Context, bail, ensure};
use fireside_core::files::{FileCommand, FileEvent, OutgoingFile, Post, Source, new_id};
use fireside_core::{Command, CoreHandle, Event, ServerEvent};
use fireside_proto::search::SearchQuery;
use fireside_proto::{
    AdminAction, AttachmentId, Channel, ChannelId, ChannelKind, ChannelRead, ClientMsg, EVERYONE_ROLE, MessageId,
    Permissions, RoleId, ServerMsg, SessionId, TextMessage, UserInfo, VOICE_CHAT_SINCE,
};

mod support;
use support::{Server, TIMEOUT, ok};

struct Client {
    name: &'static str,
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    uid: String,
    port: u16,
    version: u32,
    session: SessionId,
    channels: Vec<Channel>,
    users: Vec<UserInfo>,
}

impl Client {
    fn start(name: &'static str, nickname: &str, dir: &Path, port: u16) -> anyhow::Result<Self> {
        let (core, rx, uid) = support::client(nickname, dir)?;
        Ok(Self { name, core, rx, uid, port, version: 0, session: 0, channels: Vec::new(), users: Vec::new() })
    }

    fn connect(&mut self, key: Option<String>) -> anyhow::Result<()> {
        let address = format!("127.0.0.1:{}", self.port);
        self.core.send(Command::Connect { server: 1, address, fingerprint: None, privilege_key: key });
        let hello = self.event("connected", |e| match e {
            ServerEvent::Connected { version, session, channels, users, .. } => {
                Some((version, session, channels, users))
            }
            _ => None,
        })?;
        (self.version, self.session, self.channels, self.users) = hello;
        Ok(())
    }

    fn send(&self, msg: ClientMsg) {
        self.core.send(Command::Send { server: 1, msg });
    }

    fn event<T>(&mut self, what: &str, mut pick: impl FnMut(ServerEvent) -> Option<T>) -> anyhow::Result<T> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self.rx.recv_timeout(left).with_context(|| format!("[{}] timed out: {what}", self.name))?;
            let Event::Server { event, .. } = event else { continue };
            match &event {
                ServerEvent::Rejected(why) => bail!("[{}] rejected: {why}", self.name),
                ServerEvent::Message(ServerMsg::ChannelsUpdated(channels)) => self.channels = channels.clone(),
                ServerEvent::Message(ServerMsg::UserUpdated(user) | ServerMsg::UserJoined(user)) => {
                    self.users.retain(|u| u.session != user.session);
                    self.users.push(user.clone());
                }
                _ => {}
            }
            if let Some(found) = pick(event) {
                return Ok(found);
            }
        }
    }

    fn message<T>(&mut self, what: &str, mut pick: impl FnMut(ServerMsg) -> Option<T>) -> anyhow::Result<T> {
        self.event(what, |e| match e {
            ServerEvent::Message(m) => pick(m),
            _ => None,
        })
    }

    /// Sends it and waits for the answer `pick` takes, or fails with the server's refusal.
    fn ask<T>(&mut self, msg: ClientMsg, mut pick: impl FnMut(ServerMsg) -> Option<T>) -> anyhow::Result<T> {
        let what = format!("{msg:?}");
        self.send(msg);
        self.message(&what, |m| match m {
            ServerMsg::Error { message } => Some(Err(message)),
            m => pick(m).map(Ok),
        })?
        .map_err(anyhow::Error::msg)
    }

    /// Why the server won't do it.
    fn refused(&mut self, msg: ClientMsg) -> anyhow::Result<String> {
        let what = format!("[{}] nothing said about {msg:?}", self.name);
        // Everything it sent before now has arrived once it answers the second one.
        self.send(msg);
        self.send(ClientMsg::FetchMembers);
        self.message(&what, |m| match m {
            ServerMsg::Error { message } => Some(Ok(message)),
            ServerMsg::Members(_) => Some(Err(anyhow::anyhow!(what.clone()))),
            _ => None,
        })?
    }

    /// Everything the server has said so far.
    fn heard(&mut self) -> anyhow::Result<Vec<ServerMsg>> {
        self.send(ClientMsg::FetchMembers);
        let mut all = Vec::new();
        self.message("members", |m| {
            let last = matches!(m, ServerMsg::Members(_));
            all.push(m);
            last.then_some(())
        })?;
        Ok(all)
    }

    fn say(&mut self, channel: ChannelId, body: &str) -> anyhow::Result<TextMessage> {
        self.post(text(channel, body))
    }

    fn post(&mut self, msg: ClientMsg) -> anyhow::Result<TextMessage> {
        let ClientMsg::SendText { body, .. } = &msg else { bail!("not a message") };
        let body = body.clone();
        self.ask(msg, |m| match m {
            ServerMsg::Text(t) if t.body == body => Some(t),
            _ => None,
        })
    }

    /// Someone else's message arriving.
    fn hears(&mut self, body: &str) -> anyhow::Result<TextMessage> {
        self.message(body, |m| match m {
            ServerMsg::Text(t) if t.body == body => Some(t),
            _ => None,
        })
    }

    fn fetch(&mut self, id: AttachmentId) -> anyhow::Result<Result<Arc<[u8]>, String>> {
        self.core.send(Command::File(FileCommand::Fetch(Source::Channel { server: 1, id, size: 5 })));
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if let Event::File(FileEvent::Fetched { key, result }) = self.rx.recv_timeout(left).context("fetching")?
                && key.id == id
            {
                return Ok(result);
            }
        }
    }

    fn history(&mut self, channel: ChannelId) -> anyhow::Result<Vec<TextMessage>> {
        self.ask(ClientMsg::FetchHistory { channel }, |m| match m {
            ServerMsg::History { channel: c, messages } if c == channel => Some(messages),
            _ => None,
        })
    }

    fn around(&mut self, channel: ChannelId, message: MessageId) -> anyhow::Result<Vec<TextMessage>> {
        self.ask(ClientMsg::FetchHistoryAround { channel, message }, |m| match m {
            ServerMsg::HistoryAround { messages, .. } => Some(messages),
            _ => None,
        })
    }

    fn search(&mut self, words: &str) -> anyhow::Result<Vec<MessageId>> {
        let query = SearchQuery { text: words.into(), ..Default::default() };
        self.ask(ClientMsg::SearchMessages { id: 1, query, before: None }, |m| match m {
            ServerMsg::SearchResults { messages, .. } => Some(messages.iter().map(|m| m.id).collect()),
            _ => None,
        })
    }

    fn mentions(&mut self) -> anyhow::Result<Vec<MessageId>> {
        self.ask(ClientMsg::FetchMentions { id: 0, before: None, unread_only: true }, |m| match m {
            ServerMsg::Mentions { messages, .. } => Some(messages.iter().map(|m| m.id).collect()),
            _ => None,
        })
    }

    fn reads(&mut self) -> anyhow::Result<Vec<ChannelRead>> {
        self.ask(ClientMsg::FetchReadState, |m| match m {
            ServerMsg::ReadState(reads) => Some(reads),
            _ => None,
        })
    }

    /// `(unread, mentions)`, or `None` if the server doesn't list the channel.
    fn unread(&mut self, channel: ChannelId) -> anyhow::Result<Option<(u32, u32)>> {
        Ok(self.reads()?.iter().find(|r| r.channel == channel).map(|r| (r.unread, r.mentions)))
    }

    /// Waits until this session is in `channel`'s call, or in none.
    fn in_call(&mut self, channel: Option<ChannelId>) -> anyhow::Result<()> {
        let me = self.session;
        if self.users.iter().any(|u| u.session == me && u.voice_channel == channel) {
            return Ok(());
        }
        let hit = move |u: UserInfo| (u.session == me && u.voice_channel == channel).then_some(());
        self.message("moving between calls", |m| if let ServerMsg::UserUpdated(u) = m { hit(u) } else { None })
    }

    fn join(&mut self, channel: ChannelId) -> anyhow::Result<()> {
        self.send(ClientMsg::JoinVoice { channel });
        self.in_call(Some(channel))
    }

    /// Runs an admin action that ends in a new list of channels.
    fn change(&mut self, action: AdminAction) -> anyhow::Result<()> {
        self.ask(ClientMsg::Admin(action), |m| matches!(m, ServerMsg::ChannelsUpdated(_)).then_some(()))
    }

    /// Waits until `channel` is listed, or isn't.
    fn sees(&mut self, channel: ChannelId, there: bool) -> anyhow::Result<()> {
        let listed = |channels: &[Channel]| channels.iter().any(|c| c.id == channel);
        if listed(&self.channels) == there {
            return Ok(());
        }
        self.message("the channel list", |m| match m {
            ServerMsg::ChannelsUpdated(channels) => (listed(&channels) == there).then_some(()),
            _ => None,
        })
    }

    fn channel(&self, kind: ChannelKind) -> anyhow::Result<ChannelId> {
        self.channels.iter().find(|c| c.kind == kind).map(|c| c.id).with_context(|| format!("no {kind:?} channel"))
    }
}

fn text(channel: ChannelId, body: &str) -> ClientMsg {
    ClientMsg::SendText {
        channel,
        body: body.into(),
        pings: Vec::new(),
        role_pings: Vec::new(),
        reply_to: None,
        attachments: Vec::new(),
    }
}

fn overwrite(channel: ChannelId, role: RoleId, allow: Permissions, deny: Permissions) -> AdminAction {
    AdminAction::SetChannelOverwrite {
        channel,
        role,
        change: Permissions::VIEW_CHANNELS | Permissions::SEND_MESSAGES | Permissions::CONNECT_VOICE,
        allow,
        deny,
    }
}

/// This version's client on a server from before voice chats: it still talks, and voice channels
/// have nothing to say.
fn on_an_old_server(exe: PathBuf, dir: &Path, port: u16) -> anyhow::Result<()> {
    let mut server = Server::new(&exe, dir, "Voice chat test", port)?;
    server.start()?;
    let mut bob = Client::start("new-on-old", "Bob", &dir.join("bob"), port)?;
    bob.connect(None)?;
    ensure!(bob.version < VOICE_CHAT_SINCE, "that server isn't old");
    let (general, lounge) = (bob.channel(ChannelKind::Text)?, bob.channel(ChannelKind::Voice)?);
    let why = bob.refused(text(lounge, "anyone?"))?;
    println!("[old server] version {}, refuses: {why}", bob.version);
    bob.say(general, "text channels work")?;
    ensure!(bob.unread(lounge)?.is_none(), "the old server counts voice chats");
    server.stop();
    ok("on an old server, voice channels have no chat and everything else works");
    Ok(())
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "error".into()))
        .init();
    let mut args = std::env::args().skip(1);
    let exe = PathBuf::from(args.next().context("usage: voice_chat <fireside-server> <new scratch dir>")?);
    let dir = PathBuf::from(args.next().context("missing scratch dir")?);
    ensure!(!dir.exists(), "{} exists: name a new directory", dir.display());
    let port = std::env::var("PORT").ok().map_or(Ok(7941), |p| p.parse())?;

    let mut server = Server::new(&exe, &dir, "Voice chat test", port)?;
    let key = server.admin_key()?;
    server.start()?;
    let (pc_dir, phone_dir) = (dir.join("bob-pc"), dir.join("bob-phone"));
    std::fs::create_dir_all(&phone_dir)?;
    let mut alice = Client::start("alice", "Alice", &dir.join("alice"), port)?;
    let mut carol = Client::start("carol", "Carol", &dir.join("carol"), port)?;
    let mut pc = Client::start("bob-pc", "Bob", &pc_dir, port)?;
    std::fs::copy(pc_dir.join("identity.toml"), phone_dir.join("identity.toml"))?;
    let mut phone = Client::start("bob-phone", "Bob", &phone_dir, port)?;
    let bob = pc.uid.clone();

    alice.connect(Some(key))?;
    let (general, lounge) = (alice.channel(ChannelKind::Text)?, alice.channel(ChannelKind::Voice)?);
    alice.change(AdminAction::CreateChannel { name: "Party".into(), kind: ChannelKind::Voice, category: None })?;
    let party = alice.channels.iter().find(|c| c.name == "Party").context("no Party")?.id;
    for c in [&mut carol, &mut pc, &mut phone] {
        c.connect(None)?;
    }
    ensure!(pc.history(lounge)?.is_empty() && pc.unread(lounge)? == Some((0, 0)));
    ok("a voice channel has its chat with no setup, empty, with nothing unread");

    // Nobody is in the call yet. Then Carol is: muted, deafened, and both by the server too.
    pc.say(lounge, "is anyone about?")?;
    carol.hears("is anyone about?")?;
    carol.join(lounge)?;
    let mute = AdminAction::SetUserVoice { session: carol.session, server_mute: true, server_deaf: true };
    alice.send(ClientMsg::Admin(mute));
    let me = carol.session;
    let state = carol.message("being muted", |m| match m {
        ServerMsg::UserUpdated(u) if u.session == me && u.voice.server_mute => Some(u.voice),
        _ => None,
    })?;
    ensure!(state.self_mute && state.self_deaf && state.server_deaf, "{state:?}");
    let typed = carol.say(lounge, "can't talk, typing instead")?;
    ensure!(pc.hears("can't talk, typing instead")?.channel == lounge);
    ok("people in the call and out of it share the chat, muted and deafened ones too");

    // Everything else a message can do, from outside the call.
    carol.send(ClientMsg::Typing { channel: lounge });
    pc.message("typing", |m| matches!(m, ServerMsg::Typing { channel, .. } if channel == lounge).then_some(()))?;
    let map = OutgoingFile {
        id: new_id().map_err(anyhow::Error::msg)?,
        name: "map.txt".into(),
        media_type: "text/plain".into(),
        bytes: b"left!"[..].into(),
        preview: None,
    };
    let post = Post {
        channel: lounge,
        body: "@Alice here's the map".into(),
        pings: vec![alice.uid.clone()],
        role_pings: Vec::new(),
        reply_to: Some(typed.id),
    };
    pc.core.send(Command::File(FileCommand::Post { job: 1, server: 1, post, files: vec![map] }));
    let answer = pc.hears("@Alice here's the map")?;
    ensure!(answer.reply.is_some() && answer.attachments.len() == 1, "{answer:?}");
    let file = answer.attachments[0].id;
    ensure!(carol.fetch(file)?.is_ok_and(|bytes| *bytes == *b"left!"));
    let edit = ClientMsg::EditMessage {
        channel: lounge,
        message: answer.id,
        body: "@Alice here's the right map".into(),
        pings: vec![alice.uid.clone()],
        role_pings: Vec::new(),
    };
    pc.ask(edit, |m| matches!(m, ServerMsg::MessageEdited(_)).then_some(()))?;
    let react = ClientMsg::React { channel: lounge, message: answer.id, emoji: "👍".into(), add: true };
    carol.ask(react, |m| matches!(m, ServerMsg::Reacted { .. }).then_some(()))?;
    let pin = ClientMsg::SetPinned { channel: lounge, message: answer.id, pinned: true };
    alice.ask(pin, |m| matches!(m, ServerMsg::PinChanged(_)).then_some(()))?;
    let oops = pc.say(lounge, "wrong channel")?;
    let delete = ClientMsg::DeleteMessage { channel: lounge, message: oops.id };
    pc.ask(delete, |m| matches!(m, ServerMsg::MessageDeleted { .. }).then_some(()))?;
    ok("typing, files, replies, edits, reactions, pins and deletion work there");

    // Read on one device, unread on nobody's else.
    ensure!(alice.unread(lounge)? == Some((3, 1)) && alice.mentions()? == [answer.id]);
    let news = carol.say(lounge, "ready when you are")?;
    ensure!(pc.unread(lounge)?.context("not listed")?.0 >= 1);
    pc.send(ClientMsg::MarkRead { channels: vec![(lounge, news.id)] });
    phone.message("what the PC read", |m| match m {
        ServerMsg::ReadState(r) => r.iter().any(|r| r.channel == lounge && r.read == news.id).then_some(()),
        _ => None,
    })?;
    ensure!(phone.unread(lounge)? == Some((0, 0)) && alice.unread(lounge)? == Some((4, 1)));
    ok("unread counts, mentions and read positions, across devices");

    println!("[server] restarting");
    server.stop();
    for c in [&mut alice, &mut carol, &mut pc, &mut phone] {
        c.core.send(Command::Disconnect { server: 1 });
    }
    server.start()?;
    for c in [&mut alice, &mut carol, &mut pc, &mut phone] {
        // Whatever came before the restart is old news.
        while c.rx.try_recv().is_ok() {}
        c.connect(None)?;
    }
    let kept = carol.history(lounge)?;
    ensure!(kept.len() == 4 && kept.iter().all(|m| m.id != oops.id), "{kept:?}");
    let m = kept.iter().find(|m| m.id == answer.id).context("the answer is gone")?;
    ensure!(m.edited_at.is_some() && m.pinned.is_some() && m.reactions.len() == 1 && m.attachments.len() == 1);
    ensure!(alice.unread(lounge)? == Some((4, 1)) && phone.unread(lounge)? == Some((0, 0)));
    ok("it all outlasts a restart");

    // Neither Connect nor the call has a say; Send messages does.
    alice.change(overwrite(lounge, EVERYONE_ROLE, Permissions::NONE, Permissions::CONNECT_VOICE))?;
    println!("[carol] can't join: {}", carol.refused(ClientMsg::JoinVoice { channel: lounge })?);
    carol.say(lounge, "can't join, can write")?;
    alice.change(overwrite(lounge, EVERYONE_ROLE, Permissions::NONE, Permissions::SEND_MESSAGES))?;
    carol.join(lounge)?;
    println!("[carol] can't write: {}", carol.refused(text(lounge, "in the call"))?);
    ensure!(carol.history(lounge)?.len() == 5, "reading it is fine");
    ok("Send messages decides who writes, in the call or not");

    // Hidden from everyone but one role, which Bob gets.
    let role = AdminAction::CreateRole {
        name: "Raiders".into(),
        color: None,
        permissions: Permissions::NONE,
        hoist: false,
        mentionable: false,
    };
    let raiders = alice.ask(ClientMsg::Admin(role), |m| match m {
        ServerMsg::RolesUpdated(roles) => roles.iter().find(|r| r.name == "Raiders").map(|r| r.id),
        _ => None,
    })?;
    alice.send(ClientMsg::Admin(AdminAction::SetMemberRole { uid: bob.clone(), role: raiders, granted: true }));
    alice.change(overwrite(lounge, raiders, Permissions::VIEW_CHANNELS, Permissions::NONE))?;
    alice.change(overwrite(lounge, EVERYONE_ROLE, Permissions::NONE, Permissions::VIEW_CHANNELS))?;
    carol.in_call(None)?;
    carol.sees(lounge, false)?;
    let secret = pc.say(lounge, "the password is swordfish")?;
    ensure!(phone.hears(&secret.body)?.id == secret.id);
    let told = carol.heard()?;
    ensure!(!told.iter().any(|m| matches!(m, ServerMsg::Text(t) if t.channel == lounge)), "Carol heard it");
    ensure!(carol.unread(lounge)?.is_none() && carol.search("swordfish")?.is_empty());
    ensure!(carol.around(lounge, secret.id).map_or(true, |m| m.is_empty()), "a link opened it");
    ensure!(carol.history(lounge).map_or(true, |m| m.is_empty()));
    println!("[carol] can't see it: {}", carol.refused(text(lounge, "hello?"))?);
    ensure!(carol.fetch(file)?.is_err(), "the file was given out");
    ensure!(phone.search("swordfish")? == [secret.id]);
    ensure!(phone.around(lounge, secret.id)?.iter().any(|m| m.id == secret.id));
    ok("losing View channel ends the call and hides messages, counts, search, links and files");

    // IRC signs in as Bob, who can see it.
    let mut irc = server.irc(&bob, "server-time message-tags batch draft/chathistory draft/read-marker")?;
    irc.until(" 366 ")?;
    irc.line("LIST")?;
    let mut listed = Vec::new();
    loop {
        let line = irc.until(" 32")?;
        if line.contains(" 323 ") {
            break;
        }
        listed.push(line);
    }
    ensure!(!listed.is_empty() && listed.iter().all(|l| !l.to_lowercase().contains("lounge")), "{listed:?}");
    irc.line("PRIVMSG #lounge :from IRC")?;
    irc.until(" 40")?;
    alice.say(lounge, "not for IRC")?;
    alice.say(general, "for everyone")?;
    let first = irc.until("for ")?;
    ensure!(first.contains("for everyone"), "IRC heard the call's chat: {first}");
    ok("IRC doesn't list, take or repeat voice channels' chats");

    // From one call to the other, and then that one is deleted.
    pc.join(lounge)?;
    pc.say(lounge, "moving")?;
    pc.join(party)?;
    pc.say(party, "moved")?;
    pc.say(lounge, "still here too")?;
    ensure!(phone.hears("moved")?.channel == party, "the phone isn't in either call");
    alice.change(AdminAction::DeleteChannel { channel: party })?;
    pc.in_call(None)?;
    pc.sees(party, false)?;
    println!("[bob-pc] it's gone: {}", pc.refused(text(party, "hello?"))?);
    ensure!(pc.unread(party)?.is_none() && pc.search("moved")?.is_empty());
    ensure!(pc.history(party).map_or(true, |m| m.is_empty()));
    ok("moving between calls leaves both chats open, and a deleted channel takes its own along");

    server.stop();
    if let Ok(old) = std::env::var("OLD_SERVER") {
        on_an_old_server(old.into(), &dir.join("old"), port + 3)?;
    }
    println!("all checks passed");
    Ok(())
}
