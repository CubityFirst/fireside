//! End-to-end check of read positions, mentions and catching up, on a real server with three
//! identities, one of them on two devices and IRC.
//!
//! ```text
//! cargo build -p fireside-server
//! cargo run -p fireside-core --example catch_up -- target/debug/fireside-server <new scratch dir>
//! ```
//!
//! It runs the server itself, with its data and every identity in the scratch directory, on
//! 127.0.0.1 (UDP port `PORT`, 7931 unless set, and IRC on the TCP port after it), and restarts it
//! halfway. Alice is the admin. Bob, on a PC and a phone, misses more than a page of messages, and
//! switches identities at the end.
//! Carol is there to be left alone.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::{Command, CoreHandle, Event, ServerEvent};
use fireside_proto::{Channel, ChannelId, ChannelKind, ChannelRead, ClientMsg, MessageId, ServerMsg, TextMessage};

mod support;
use support::{Server, TIMEOUT, ok};

/// More than a page of history (50).
const MISSED: usize = 70;
/// How many people write them.
const CROWD: usize = 8;

struct Client {
    name: &'static str,
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    uid: String,
    port: u16,
    channels: Vec<Channel>,
}

impl Client {
    fn start(name: &'static str, nickname: &str, dir: &Path, port: u16) -> anyhow::Result<Self> {
        let (core, rx, uid) = support::client(nickname, dir)?;
        Ok(Self { name, core, rx, uid, port, channels: Vec::new() })
    }

    fn connect(&mut self, key: Option<String>) -> anyhow::Result<()> {
        let address = format!("127.0.0.1:{}", self.port);
        self.core.send(Command::Connect { server: 1, address, fingerprint: None, privilege_key: key });
        self.channels = self.event("connected", |e| match e {
            ServerEvent::Connected { channels, .. } => Some(channels),
            _ => None,
        })?;
        Ok(())
    }

    fn disconnect(&mut self) -> anyhow::Result<()> {
        self.core.send(Command::Disconnect { server: 1 });
        self.event("disconnected", |e| matches!(e, ServerEvent::Disconnected { .. }).then_some(()))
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
            if let ServerEvent::Rejected(why) = &event {
                bail!("[{}] rejected: {why}", self.name);
            }
            if let ServerEvent::Message(ServerMsg::ChannelsUpdated(channels)) = &event {
                self.channels = channels.clone();
            }
            if let ServerEvent::Message(ServerMsg::Error { message }) = &event {
                println!("[{}] error from the server: {message}", self.name);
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

    fn say(&mut self, channel: ChannelId, body: &str, pings: &[&str]) -> anyhow::Result<MessageId> {
        loop {
            self.send(ClientMsg::SendText {
                channel,
                body: body.into(),
                pings: pings.iter().map(|p| (*p).to_owned()).collect(),
                role_pings: Vec::new(),
                reply_to: None,
                attachments: Vec::new(),
            });
            let sent = self.message(body, |m| match m {
                ServerMsg::Text(t) if t.channel == channel && t.body == body => Some(Ok(t.id)),
                ServerMsg::TextTooSoon { retry_after_ms, .. } => Some(Err(retry_after_ms)),
                _ => None,
            })?;
            match sent {
                Ok(id) => return Ok(id),
                // The server's flood limit.
                Err(wait) => std::thread::sleep(Duration::from_millis(u64::from(wait) + 20)),
            }
        }
    }

    fn reads(&mut self, what: &str) -> anyhow::Result<Vec<ChannelRead>> {
        self.message(what, |m| match m {
            ServerMsg::ReadState(reads) => Some(reads),
            _ => None,
        })
    }

    fn state(&mut self) -> anyhow::Result<Vec<ChannelRead>> {
        self.send(ClientMsg::FetchReadState);
        self.reads("read state")
    }

    fn channel_state(&mut self, channel: ChannelId) -> anyhow::Result<ChannelRead> {
        self.state()?.into_iter().find(|r| r.channel == channel).context("that channel isn't listed")
    }

    fn mark(&mut self, channels: Vec<(ChannelId, MessageId)>) -> anyhow::Result<Vec<ChannelRead>> {
        self.send(ClientMsg::MarkRead { channels });
        self.reads("answer to marking")
    }

    fn mentions(&mut self, unread_only: bool) -> anyhow::Result<Vec<MessageId>> {
        self.send(ClientMsg::FetchMentions { id: 0, before: None, unread_only });
        self.message("mentions", |m| match m {
            ServerMsg::Mentions { messages, .. } => Some(messages.iter().map(|m| m.id).collect()),
            _ => None,
        })
    }

    /// Fails if the server said anything about read state that wasn't asked for. Everything it
    /// sent before now has arrived once it answers.
    fn heard_nothing(&mut self) -> anyhow::Result<()> {
        self.send(ClientMsg::FetchMembers);
        let name = self.name;
        let mut told = false;
        self.message("members", |m| match m {
            ServerMsg::ReadState(_) => {
                told = true;
                None
            }
            ServerMsg::Members(_) => Some(()),
            _ => None,
        })?;
        ensure!(!told, "[{name}] was told about read state");
        Ok(())
    }

    /// Waits for everything the server has sent so far, and forgets it.
    fn settle(&mut self) -> anyhow::Result<()> {
        self.send(ClientMsg::FetchMembers);
        self.message("members", |m| matches!(m, ServerMsg::Members(_)).then_some(()))
    }

    fn text_channel(&self, name: &str) -> Option<ChannelId> {
        self.channels.iter().find(|c| c.kind == ChannelKind::Text && c.name == name).map(|c| c.id)
    }
}

/// `(unread, mentions, first unread)`.
fn counts(r: &ChannelRead) -> (u32, u32, Option<MessageId>) {
    (r.unread, r.mentions, r.first_unread)
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .init();
    let mut args = std::env::args().skip(1);
    let exe = PathBuf::from(args.next().context("usage: catch_up <fireside-server> <new scratch dir>")?);
    let dir = PathBuf::from(args.next().context("missing scratch dir")?);
    ensure!(!dir.exists(), "{} exists: name a new directory", dir.display());
    let port = std::env::var("PORT").ok().map_or(Ok(7931), |p| p.parse())?;

    let mut server = Server::new(&exe, &dir, "Catch-up test", port)?;
    let key = server.admin_key()?;
    server.start()?;
    let (pc_dir, phone_dir) = (dir.join("bob-pc"), dir.join("bob-phone"));
    for d in [&pc_dir, &phone_dir] {
        std::fs::create_dir_all(d)?;
    }
    let mut alice = Client::start("alice", "Alice", &dir.join("alice"), port)?;
    let mut carol = Client::start("carol", "Carol", &dir.join("carol"), port)?;
    let mut pc = Client::start("bob-pc", "Bob", &pc_dir, port)?;
    std::fs::copy(pc_dir.join("identity.toml"), phone_dir.join("identity.toml"))?;
    let mut phone = Client::start("bob-phone", "Bob", &phone_dir, port)?;
    ensure!(pc.uid == phone.uid && pc.uid != alice.uid && pc.uid != carol.uid);
    let bob = pc.uid.clone();

    alice.connect(Some(key))?;
    let general = alice.text_channel("general").context("no #general")?;
    let old = alice.say(general, "from before Bob joined", &[])?;
    pc.connect(None)?;
    carol.connect(None)?;
    ensure!(counts(&pc.channel_state(general)?) == (0, 0, None), "a newcomer starts from now");
    ok("a newcomer has nothing unread");
    pc.disconnect()?;

    // Away: more than a page, with a mention near the start, an @everyone and an @here.
    // From several people, who don't run into the limit on how fast one may write.
    let mut others = Vec::new();
    for i in 0..CROWD {
        let mut other = Client::start("other", &format!("Other {i}"), &dir.join(format!("other-{i}")), port)?;
        other.connect(None)?;
        others.push(other);
    }
    let mut ids = Vec::new();
    for i in 0..MISSED {
        ids.push(match i {
            4 => alice.say(general, "@Bob are you coming?", &[&bob])?,
            30 => alice.say(general, "@everyone raid at eight", &[])?,
            60 => alice.say(general, "@here starting now", &[])?,
            _ => others[i % CROWD].say(general, &format!("message {i}"), &[])?,
        });
    }
    drop(others);
    let last = ids[MISSED - 1];
    pc.connect(None)?;
    phone.connect(None)?;
    let state = pc.channel_state(general)?;
    println!("[bob-pc] back: {state:?}");
    ensure!(counts(&state) == (MISSED as u32, 2, Some(ids[0])), "@here was for whoever was there");
    ensure!(counts(&phone.channel_state(general)?) == counts(&state));
    ensure!(carol.channel_state(general)?.mentions == 2, "Carol was there: @everyone and @here");
    ok("everything missed is counted, the same on both devices");

    // The first unread message is further back than what opening the channel loads.
    pc.send(ClientMsg::FetchHistory { channel: general });
    let newest: Vec<TextMessage> = pc.message("history", |m| match m {
        ServerMsg::History { messages, .. } => Some(messages),
        _ => None,
    })?;
    ensure!(newest.first().is_some_and(|m| m.id > ids[0]) && newest.last().is_some_and(|m| m.id == last));
    pc.send(ClientMsg::FetchHistoryAround { channel: general, message: ids[0] });
    let around = pc.message("the messages around the first unread one", |m| match m {
        ServerMsg::HistoryAround { messages, .. } => Some(messages),
        _ => None,
    })?;
    let at = around.iter().position(|m| m.id == ids[0]).context("the first unread message isn't there")?;
    ensure!(around[at - 1].id == old && around[at + 1].id == ids[1]);
    ok("the first unread message is a page away, and reachable");

    ensure!(pc.mentions(false)? == [ids[30], ids[4]] && pc.mentions(true)? == [ids[30], ids[4]]);
    ok("the mentions missed are listed, newest first");

    // Reading on one device is reading on the other; the one that's behind can't undo it.
    pc.mark(vec![(general, ids[9])])?;
    let told = phone.reads("told what the PC read")?;
    ensure!(counts(&told[0]) == (MISSED as u32 - 10, 1, Some(ids[10])), "{told:?}");
    let answer = phone.mark(vec![(general, ids[2])])?;
    ensure!(answer[0].read == ids[9], "went back: {answer:?}");
    pc.heard_nothing()?;
    carol.heard_nothing()?;
    ensure!(pc.mentions(true)? == [ids[30]]);
    ok("devices share one position, it only moves forward, and nobody else hears");

    // Restarted, with everyone thrown off.
    println!("[server] restarting");
    server.stop();
    for c in [&mut alice, &mut pc, &mut phone, &mut carol] {
        c.core.send(Command::Disconnect { server: 1 });
    }
    server.start()?;
    for c in [&mut alice, &mut pc, &mut phone, &mut carol] {
        // Whatever came before the restart is old news.
        while c.rx.try_recv().is_ok() {}
        c.connect(None)?;
    }
    ensure!(counts(&pc.channel_state(general)?) == (MISSED as u32 - 10, 1, Some(ids[10])));
    ok("positions and mentions outlast a restart");

    // IRC shares the same position, both ways.
    let mut irc = server.irc(&bob, "server-time message-tags batch draft/chathistory draft/read-marker")?;
    let marker = irc.until(" MARKREAD #general ")?;
    ensure!(marker.contains("timestamp="), "IRC doesn't know what the app read: {marker}");
    irc.until(" 366 ")?;
    irc.line("MARKREAD #general timestamp=2999-01-01T00:00:00.000Z")?;
    let told = pc.reads("told what IRC read")?;
    ensure!(counts(&told[0]) == (0, 0, None) && told[0].read == last, "{told:?}");
    // Sent right after a marker that says "now".
    let next = alice.say(general, "one more", &[])?;
    let state = pc.channel_state(general)?;
    ensure!(counts(&state) == (1, 0, Some(next)), "{state:?}");
    pc.mark(vec![(general, next)])?;
    irc.until(" MARKREAD #general timestamp=")?;
    ok("IRC and the app share a position");

    // Deleted while unread.
    let gone = alice.say(general, "@Bob never mind", &[&bob])?;
    let stays = alice.say(general, "@Bob this one", &[&bob])?;
    ensure!(counts(&pc.channel_state(general)?) == (2, 2, Some(gone)));
    alice.send(ClientMsg::DeleteMessage { channel: general, message: gone });
    pc.message("deleted", |m| matches!(m, ServerMsg::MessageDeleted { message, .. } if message == gone).then_some(()))?;
    ensure!(counts(&pc.channel_state(general)?) == (1, 1, Some(stays)) && pc.mentions(true)? == [stays]);
    ok("a deleted message isn't unread any more");

    // Mark all as read, on every channel there is, reaches the phone. Alice's and Carol's stay.
    let all = pc.state()?.iter().map(|r| (r.channel, r.latest)).collect();
    while phone.rx.try_recv().is_ok() {}
    pc.mark(all)?;
    ensure!(phone.state()?.iter().all(|r| r.unread == 0));
    ensure!(carol.channel_state(general)?.unread > 0, "Carol hasn't read anything");
    ok("everything marked read on one device is read on the other, and only for Bob");

    // Read just before switching to another identity: it still counts for Bob, and only for him.
    let last = alice.say(general, "one for the road", &[])?;
    phone.settle()?;
    ensure!(phone.channel_state(general)?.unread == 1);
    pc.core.send(Command::CreateIdentity { nickname: "Robin".into() });
    let robin = loop {
        if let Event::IdentityAdded(added) = pc.rx.recv_timeout(TIMEOUT).context("no new identity")? {
            break added.uid;
        }
    };
    pc.send(ClientMsg::MarkRead { channels: vec![(general, last)] });
    pc.core.send(Command::SwitchIdentity { uid: robin });
    let told = phone.reads("told what was read before the switch")?;
    ensure!(told[0].read == last && told[0].unread == 0, "{told:?}");
    while !matches!(pc.rx.recv_timeout(TIMEOUT).context("not switched")?, Event::IdentitySwitched) {}
    pc.connect(None)?;
    ensure!(counts(&pc.channel_state(general)?) == (0, 0, None), "Robin is new here");
    let next = alice.say(general, "hello Robin", &[])?;
    ensure!(phone.channel_state(general)?.unread == 1 && pc.channel_state(general)?.unread == 1);
    phone.mark(vec![(general, next)])?;
    ensure!(pc.channel_state(general)?.unread == 1, "Robin was marked with Bob");
    ok("what was read just before switching identities counts, for the old one alone");

    server.stop();
    println!("all checks passed");
    Ok(())
}
