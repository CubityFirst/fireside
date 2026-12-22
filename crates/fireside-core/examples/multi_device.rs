//! End-to-end test of one identity on several devices at once, against a running test server.
//!
//! ```text
//! cargo run -p fireside-core --example multi_device -- "fireside://localhost:7799?fp=..." <scratch dir> <admin key>
//! ```
//!
//! Uses `<scratch dir>/ash-pc` and `<scratch dir>/ash-phone` (the same identity, copied) and
//! `<scratch dir>/misty` (another one, made admin with `<admin key>` on her first connect) as
//! three clients' data directories, and checks:
//!
//! 1. all three stay connected, and Misty sees Ash as one person with two sessions;
//! 2. a message from the phone shows on the PC as Ash's own;
//! 3. a nickname change on the PC reaches the phone's session too;
//! 4. joining voice on the PC takes the phone out of voice and tells it why;
//! 5. a kick from Misty removes both of Ash's devices.
//!
//! With `IRC=127.0.0.1:6667 IRC_PASSWORD=...` (an IRC password for Ash, from `fireside-server irc
//! password <uid>`, on the server's plaintext port) an IRC client signs in as Ash too: it should
//! see Ash once in NAMES, the phone's message as from Ash, and be closed by the kick. The first run
//! prints Ash's UID to make the password for.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::{Command, CoreHandle, Event, ServerEvent, invite, store};
use fireside_proto::{AdminAction, Channel, ChannelKind, ClientMsg, ServerMsg, SessionId, UserInfo};

const TIMEOUT: Duration = Duration::from_secs(10);

struct Client {
    name: &'static str,
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    uid: String,
    session: Option<SessionId>,
    users: HashMap<SessionId, UserInfo>,
    channels: Vec<Channel>,
    /// Every control message seen, in order.
    seen: Vec<ServerMsg>,
}

impl Client {
    fn start(name: &'static str, dir: &Path, nickname: &str) -> anyhow::Result<Self> {
        let paths = store::Paths { dir: dir.to_path_buf() };
        let mut identity = store::load_or_create_identity(&paths.identity())?;
        if identity.nickname != nickname {
            identity.nickname = nickname.to_owned();
            identity.save(&paths.identity())?;
        }
        let uid = identity.uid().to_string();
        let (tx, rx) = mpsc::channel();
        let config = fireside_core::CoreConfig {
            identity,
            paths,
            auto_update_check: false,
            self_mute: true,
            self_deaf: false,
            audio: Default::default(),
        };
        let core = fireside_core::start(config, move |e| {
            let _ = tx.send(e);
        });
        println!("[{name}] identity {uid}");
        Ok(Self { name, core, rx, uid, session: None, users: HashMap::new(), channels: Vec::new(), seen: Vec::new() })
    }

    fn connect(&self, link: &str, key: Option<String>) -> anyhow::Result<()> {
        let invite = invite::parse(link).map_err(anyhow::Error::msg)?;
        self.core.send(Command::Connect {
            server: 1,
            address: invite.address,
            fingerprint: invite.fingerprint,
            privilege_key: key,
        });
        Ok(())
    }

    fn send(&self, msg: ClientMsg) {
        self.core.send(Command::Send { server: 1, msg });
    }

    /// Handles events until `done` says so, keeping the user list up to date.
    fn wait(&mut self, what: &str, mut done: impl FnMut(&Self, &Event) -> bool) -> anyhow::Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self.rx.recv_timeout(left).with_context(|| format!("[{}] timed out: {what}", self.name))?;
            if let Event::Server { event, .. } = &event {
                match event {
                    ServerEvent::Connected { session, users, channels, .. } => {
                        self.session = Some(*session);
                        self.users = users.iter().map(|u| (u.session, u.clone())).collect();
                        self.channels = channels.clone();
                    }
                    ServerEvent::Rejected(r) => bail!("[{}] rejected: {r}", self.name),
                    ServerEvent::Message(msg) => {
                        match msg {
                            ServerMsg::UserJoined(u) | ServerMsg::UserUpdated(u) => {
                                self.users.insert(u.session, u.clone());
                            }
                            ServerMsg::UserLeft { session } => {
                                self.users.remove(session);
                            }
                            _ => {}
                        }
                        self.seen.push(msg.clone());
                    }
                    _ => {}
                }
            }
            if done(self, &event) {
                println!("[{}] ok: {what}", self.name);
                return Ok(());
            }
        }
    }

    fn wait_connected(&mut self) -> anyhow::Result<()> {
        self.wait("connected", |_, e| matches!(e, Event::Server { event: ServerEvent::Connected { .. }, .. }))
    }

    /// Sessions sorted, and the people they make (as the member list shows them).
    fn sorted_users(&self) -> Vec<UserInfo> {
        let mut users: Vec<UserInfo> = self.users.values().cloned().collect();
        users.sort_by_key(|u| u.session);
        users
    }

    fn people(&self) -> Vec<String> {
        let users = self.sorted_users();
        fireside_proto::people(&users, self.session).iter().map(|u| u.nickname.clone()).collect()
    }

    fn channel(&self, kind: ChannelKind) -> anyhow::Result<i64> {
        self.channels.iter().find(|c| c.kind == kind).map(|c| c.id).context("no channel of that kind")
    }
}

fn msg_is(e: &Event, f: impl Fn(&ServerMsg) -> bool) -> bool {
    matches!(e, Event::Server { event: ServerEvent::Message(m), .. } if f(m))
}

/// A bare-bones IRC client on the plaintext port.
struct Irc {
    writer: TcpStream,
    reader: BufReader<TcpStream>,
}

impl Irc {
    fn connect(addr: &str, password: &str) -> anyhow::Result<Self> {
        let stream = TcpStream::connect(addr).with_context(|| format!("IRC at {addr}"))?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        let mut irc = Self { writer: stream.try_clone()?, reader: BufReader::new(stream) };
        irc.line(&format!("PASS {password}"))?;
        irc.line("CAP REQ :server-time echo-message")?;
        irc.line("CAP END")?;
        irc.line("NICK ashirc")?;
        irc.line("USER ash 0 * :ash")?;
        Ok(irc)
    }

    fn line(&mut self, line: &str) -> anyhow::Result<()> {
        println!("[irc] >> {line}");
        self.writer.write_all(format!("{line}\r\n").as_bytes())?;
        Ok(())
    }

    /// Reads lines until one satisfies `done`. Returns every line read.
    fn until(&mut self, what: &str, done: impl Fn(&str) -> bool) -> anyhow::Result<Vec<String>> {
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            if self.reader.read_line(&mut line).with_context(|| format!("[irc] waiting for {what}"))? == 0 {
                bail!("[irc] connection closed waiting for {what}");
            }
            let line = line.trim_end().to_owned();
            println!("[irc] << {line}");
            let finished = done(&line);
            lines.push(line);
            if finished {
                println!("[irc] ok: {what}");
                return Ok(lines);
            }
        }
    }
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .init();
    let mut args = std::env::args().skip(1);
    let link = args.next().context("usage: multi_device <invite link> <scratch dir> [admin key]")?;
    let dir = std::path::PathBuf::from(args.next().context("missing scratch dir")?);
    let admin_key = args.next();

    let (pc_dir, phone_dir) = (dir.join("ash-pc"), dir.join("ash-phone"));
    std::fs::create_dir_all(&pc_dir)?;
    std::fs::create_dir_all(&phone_dir)?;
    let mut pc = Client::start("ash-pc", &pc_dir, "Ash")?;
    // The same identity on a second device.
    std::fs::copy(pc_dir.join("identity.toml"), phone_dir.join("identity.toml"))?;
    let mut phone = Client::start("ash-phone", &phone_dir, "Ash")?;
    let mut misty = Client::start("misty", &dir.join("misty"), "Misty")?;
    ensure!(pc.uid == phone.uid, "the two devices should share an identity");

    // 1. Everyone connects; nobody is pushed out.
    misty.connect(&link, admin_key)?;
    misty.wait_connected()?;
    pc.connect(&link, None)?;
    pc.wait_connected()?;
    phone.connect(&link, None)?;
    phone.wait_connected()?;
    let (pc_session, phone_session) = (pc.session.unwrap(), phone.session.unwrap());
    misty.wait("sees both of Ash's devices", |c, _| c.users.values().filter(|u| u.uid == pc.uid).count() == 2)?;
    pc.wait("sees its other device", |c, _| c.users.contains_key(&phone_session))?;
    ensure!(!pc.seen.iter().any(|m| matches!(m, ServerMsg::Kicked { .. })), "the PC was pushed out");

    let irc_addr = std::env::var("IRC").ok();
    let mut irc = match (&irc_addr, std::env::var("IRC_PASSWORD")) {
        (Some(addr), Ok(password)) => {
            let mut irc = Irc::connect(addr, &password)?;
            let lines = irc.until("NAMES", |l| l.contains(" 366 "))?;
            let names: Vec<&str> = lines
                .iter()
                .filter(|l| l.contains(" 353 "))
                .flat_map(|l| l.rsplit(" :").next().unwrap_or("").split(' '))
                .collect();
            println!("[irc] NAMES: {names:?}");
            let ash: Vec<&&str> = names.iter().filter(|n| n.trim_start_matches('@').starts_with("Ash")).collect();
            ensure!(ash == [&"Ash"], "IRC should list Ash once, as Ash: {names:?}");
            Some(irc)
        }
        _ => {
            println!("(no IRC: set IRC and IRC_PASSWORD; make the password for {})", pc.uid);
            None
        }
    };
    if irc.is_some() {
        misty.wait("sees the IRC session too", |c, _| c.users.values().filter(|u| u.uid == pc.uid).count() == 3)?;
    }
    let people = misty.people();
    println!("[misty] {} sessions, member list: {people:?}", misty.users.len());
    ensure!(people.len() == 2, "Misty should see two people, not {people:?}");

    // 2. A message from the phone is Ash's on the PC (and in IRC, from Ash).
    let text = pc.channel(ChannelKind::Text)?;
    // Unique per run, so the history IRC replays from an earlier run can't pass for it.
    let phone_text = format!("hello from my phone {}", std::process::id());
    phone.send(ClientMsg::SendText {
        channel: text,
        body: phone_text.clone(),
        pings: Vec::new(),
        role_pings: Vec::new(),
        reply_to: None,
        attachments: Vec::new(),
    });
    let ash_uid = pc.uid.clone();
    pc.wait("gets the phone's message as its own", |_, e| {
        msg_is(e, |m| matches!(m, ServerMsg::Text(t) if t.body == phone_text && t.author_uid == ash_uid))
    })?;
    if let Some(irc) = &mut irc {
        // Live, not the history replayed on join (which has a `batch` tag, or older messages).
        let from_ash = |l: &str| l.contains(" :Ash!fs@") || l.starts_with(":Ash!fs@");
        irc.until("the phone's message, from Ash", |l| from_ash(l) && l.contains(&format!(":{phone_text}")))?;
        irc.line("PRIVMSG #general :hello from IRC")?;
        phone.wait("gets IRC's message as its own", |_, e| {
            msg_is(e, |m| matches!(m, ServerMsg::Text(t) if t.body == "hello from IRC" && t.author_uid == ash_uid))
        })?;
    }

    // 3. A new nickname on the PC reaches the phone's session too.
    pc.core.send(Command::SetNickname("Ash K".into()));
    phone.wait("its own session renamed", |c, _| c.users.get(&phone_session).is_some_and(|u| u.nickname == "Ash K"))?;
    misty.wait("both sessions renamed", |c, _| {
        c.users.values().filter(|u| u.uid == ash_uid).all(|u| u.nickname == "Ash K")
    })?;
    if let Some(irc) = &mut irc {
        irc.until("NICK for the rename", |l| l.contains(" NICK ") && l.contains("Ash_K"))?;
    }

    // 4. Voice: the PC joining takes the phone out.
    let voice = pc.channel(ChannelKind::Voice)?;
    phone.send(ClientMsg::JoinVoice { channel: voice });
    phone.wait("in voice", |c, _| c.users.get(&phone_session).is_some_and(|u| u.voice_channel == Some(voice)))?;
    pc.send(ClientMsg::JoinVoice { channel: voice });
    phone.wait("told it moved", |_, e| {
        msg_is(e, |m| matches!(m, ServerMsg::VoiceMovedElsewhere { session } if *session == pc_session))
    })?;
    phone.wait("out of voice", |c, _| c.users.get(&phone_session).is_some_and(|u| u.voice_channel.is_none()))?;
    misty.wait("sees the PC in voice and the phone out", |c, _| {
        c.users.get(&pc_session).is_some_and(|u| u.voice_channel == Some(voice))
            && c.users.get(&phone_session).is_some_and(|u| u.voice_channel.is_none())
    })?;
    let in_voice = misty.users.values().filter(|u| u.uid == ash_uid && u.voice_channel.is_some()).count();
    ensure!(in_voice == 1, "Ash should be in voice once, not {in_voice} times");
    let people = misty.people();
    println!("[misty] member list after the hand-off: {people:?}");

    // 5. Kicking Ash removes every device.
    misty.send(ClientMsg::Admin(AdminAction::Kick { session: phone_session, reason: "test kick".into() }));
    pc.wait("kicked", |_, e| msg_is(e, |m| matches!(m, ServerMsg::Kicked { .. })))?;
    phone.wait("kicked", |_, e| msg_is(e, |m| matches!(m, ServerMsg::Kicked { .. })))?;
    if let Some(irc) = &mut irc {
        irc.until("closed by the kick", |l| l.starts_with("ERROR"))?;
    }
    misty.wait("Ash gone", |c, _| !c.users.values().any(|u| u.uid == ash_uid))?;
    println!("all checks passed");
    for c in [pc, phone, misty] {
        drop(c.core);
    }
    std::thread::sleep(Duration::from_millis(500));
    Ok(())
}
