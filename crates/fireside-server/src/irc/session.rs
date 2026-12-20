//! One IRC connection: registration (CAP, SASL, NICK/USER), then IRC commands in and Fireside
//! events out.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use fireside_proto::{
    AdminAction, Channel, ChannelId, ChannelKind, ClientMsg, MAX_NICKNAME_CHARS, ServerInfo, ServerMsg, SessionId,
    TextLimit, TextMessage, UserInfo, VoiceState,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::mpsc;

use super::line::{self, Line, LineReader, Message};
use super::names::{self, fold};
use super::text;
use crate::Ctx;
use crate::conn::Client;

const VERSION: &str = concat!("fireside-server-", env!("CARGO_PKG_VERSION"));
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Quiet this long and the server sends a PING...
const PING_AFTER: Duration = Duration::from_secs(120);
/// ...and this long without an answer, it hangs up.
const TIMEOUT_AFTER: Duration = Duration::from_secs(240);
/// Events queued for a client that isn't reading before it's cut off ("SendQ exceeded").
const MAX_SENDQ: usize = 4096;
const MAX_SASL_FAILURES: u32 = 3;
/// Flood control: lines a client may send at once, and how fast that allowance comes back.
/// Past it, its lines are held back ("fake lag") rather than dropped.
const FLOOD_BURST: f64 = 20.0;
const FLOOD_PER_SEC: f64 = 2.0;
/// What a PRIVMSG or NOTICE costs from that allowance: about one chat message a second.
const MESSAGE_COST: f64 = 2.0;
const CAPS: &[&str] = &[
    "account-tag",
    "batch",
    "cap-notify",
    "echo-message",
    "extended-join",
    "message-tags",
    "multi-prefix",
    "sasl",
    "server-time",
    "setname",
    "userhost-in-names",
];
/// User part of every hostmask. The host part is the UID, so `*!*@<UID>` names an identity.
const IDENT: &str = "fs";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Continue,
    Quit,
}

pub async fn run<S>(stream: S, peer: SocketAddr, secure: bool, ctx: Arc<Ctx>) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    let mut irc = Irc::new(ctx, peer, secure, LineReader::new(reader), writer);
    let result = irc.run().await;
    // Whatever is still queued, usually the ERROR that explains why.
    let _ = irc.flush().await;
    irc.leave();
    result
}

struct Irc<S> {
    ctx: Arc<Ctx>,
    peer: SocketAddr,
    secure: bool,
    reader: LineReader<ReadHalf<S>>,
    writer: WriteHalf<S>,
    /// Lines waiting for the next [`Irc::flush`].
    out: String,
    /// The server's name in IRC messages.
    server: String,
    caps: HashSet<&'static str>,

    // Registration.
    negotiating: bool,
    cap_302: bool,
    wanted_nick: Option<String>,
    got_user: bool,
    password: Option<String>,
    /// Base64 collected so far while a SASL PLAIN exchange is under way.
    sasl: Option<String>,
    sasl_failures: u32,
    /// The UID signed in as.
    account: Option<String>,

    // Once signed in. `session` is 0 until then.
    session: SessionId,
    uid: String,
    client: Option<Client>,
    /// Every session, including other devices of the same people (and of us).
    users: BTreeMap<SessionId, UserInfo>,
    /// IRC nicknames by UID: one per person, however many devices they're on.
    nicks: HashMap<String, String>,
    /// Ids of messages this connection sent, until their live copy comes back. Those are only
    /// shown to clients with `echo-message`; our identity's messages from other devices always
    /// are.
    own_sent: HashSet<i64>,
    channels: Vec<Channel>,
    chan_names: HashMap<ChannelId, String>,
    /// Text channels this connection has left. Everyone is in every channel otherwise.
    parted: HashSet<ChannelId>,
    next_batch: u32,
    /// The range of message ids replayed per channel (the channel's latest ones, so contiguous
    /// there). Live copies of those still in the queue are
    /// skipped, so nothing shows twice.
    replayed: HashMap<ChannelId, (i64, i64)>,

    tokens: f64,
    refilled: Instant,
    last_heard: Instant,
    pinged: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send> Irc<S> {
    fn new(
        ctx: Arc<Ctx>,
        peer: SocketAddr,
        secure: bool,
        reader: LineReader<ReadHalf<S>>,
        writer: WriteHalf<S>,
    ) -> Self {
        let server = ctx.config().public_host().unwrap_or_else(|| "fireside.local".to_owned());
        Self {
            ctx,
            peer,
            secure,
            reader,
            writer,
            out: String::new(),
            server,
            caps: HashSet::new(),
            negotiating: false,
            cap_302: false,
            wanted_nick: None,
            got_user: false,
            password: None,
            sasl: None,
            sasl_failures: 0,
            account: None,
            session: 0,
            uid: String::new(),
            client: None,
            users: BTreeMap::new(),
            nicks: HashMap::new(),
            own_sent: HashSet::new(),
            channels: Vec::new(),
            chan_names: HashMap::new(),
            parted: HashSet::new(),
            next_batch: 0,
            replayed: HashMap::new(),
            tokens: FLOOD_BURST,
            refilled: Instant::now(),
            last_heard: Instant::now(),
            pinged: false,
        }
    }

    async fn run(&mut self) -> anyhow::Result<()> {
        let uid = match tokio::time::timeout(REGISTRATION_TIMEOUT, self.register()).await {
            Ok(Ok(Some(uid))) => uid,
            Ok(Ok(None)) => return Ok(()),
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                self.fatal("Registration timed out");
                return Ok(());
            }
        };
        let Some((mut rx, server)) = self.admit(uid).await? else { return Ok(()) };
        // Before reading the queue, so everything in it applies on top of the snapshot.
        self.welcome(&server).await?;
        self.serve(&mut rx).await
    }

    /// Takes this connection out of the hub, if it got in.
    fn leave(&mut self) {
        self.client = None;
        if self.session != 0 && self.ctx.hub.remove(self.session).is_some() {
            self.ctx.hub.broadcast(&ServerMsg::UserLeft { session: self.session }, None);
            tracing::info!(peer = %self.peer, uid = %self.uid, session = self.session, "IRC user disconnected");
        }
    }

    // ---- Output ----

    fn push(&mut self, line: String) {
        self.out.push_str(&line);
        self.out.push_str("\r\n");
    }

    async fn flush(&mut self) -> anyhow::Result<()> {
        if self.out.is_empty() {
            return Ok(());
        }
        let data = std::mem::take(&mut self.out);
        tokio::time::timeout(WRITE_TIMEOUT, async {
            self.writer.write_all(data.as_bytes()).await?;
            self.writer.flush().await
        })
        .await
        .map_err(|_| anyhow::anyhow!("write timed out"))??;
        Ok(())
    }

    /// Our nickname, or what the client asked for before it's signed in.
    fn me(&self) -> String {
        if let Some(nick) = self.nicks.get(&self.uid) {
            return nick.clone();
        }
        self.wanted_nick.clone().unwrap_or_else(|| "*".to_owned())
    }

    fn num(&self, code: &str) -> Line {
        Line::new(&self.server, code).arg(&self.me())
    }

    /// A numeric reply to us: `:server <code> <me> <args...> :<text>`.
    fn reply(&mut self, code: &str, args: &[&str], text: &str) {
        let mut line = self.num(code);
        for arg in args {
            line = line.arg(arg);
        }
        let line = line.text(text);
        self.push(line);
    }

    fn notice(&mut self, text: &str) {
        let line = Line::new(&self.server, "NOTICE").arg(&self.me()).text(text);
        self.push(line);
    }

    fn fatal(&mut self, why: &str) {
        let line = Line::new("", "ERROR").text(&format!("Closing Link: {why}"));
        self.push(line);
    }

    fn hostmask(nick: &str, uid: &str) -> String {
        format!("{nick}!{IDENT}@{uid}")
    }

    /// The hostmask of the person signed in as `uid`.
    fn mask_of(&self, uid: &str) -> String {
        let nick = self.nicks.get(uid).map(String::as_str).unwrap_or("*");
        Self::hostmask(nick, uid)
    }

    /// One session per person, in the order they first connected: each identity's first session
    /// (nickname, groups and profile are the same on all of them).
    fn people(&self) -> Vec<&UserInfo> {
        let mut seen = HashSet::new();
        self.users.values().filter(|u| seen.insert(u.uid.as_str())).collect()
    }

    /// The person signed in as `uid` (their first session).
    fn person(&self, uid: &str) -> Option<&UserInfo> {
        self.users.values().find(|u| u.uid == uid)
    }

    /// What IRC shows of a person besides their nickname: admin, and their Fireside nickname.
    fn person_state(&self, uid: &str) -> Option<(bool, String)> {
        self.person(uid).map(|u| (u.is_admin(), u.nickname.clone()))
    }

    fn nick_of(&self, uid: &str) -> String {
        self.nicks.get(uid).cloned().unwrap_or_else(|| "*".to_owned())
    }

    fn has(&self, cap: &str) -> bool {
        self.caps.contains(cap)
    }

    // ---- Flood control and keepalive ----

    async fn throttle(&mut self, cost: f64) {
        let now = Instant::now();
        self.tokens = (self.tokens + now.duration_since(self.refilled).as_secs_f64() * FLOOD_PER_SEC).min(FLOOD_BURST);
        self.refilled = now;
        self.tokens -= cost;
        if self.tokens < 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(-self.tokens / FLOOD_PER_SEC)).await;
            self.tokens = 0.0;
            self.refilled = Instant::now();
        }
    }

    fn keepalive(&mut self) -> Flow {
        let idle = self.last_heard.elapsed();
        if idle > TIMEOUT_AFTER {
            self.fatal(&format!("Ping timeout: {} seconds", idle.as_secs()));
            return Flow::Quit;
        }
        if idle > PING_AFTER && !self.pinged {
            let line = Line::new("", "PING").text(&self.server.clone());
            self.push(line);
            self.pinged = true;
        }
        Flow::Continue
    }

    // ---- Registration ----

    /// Runs until the client has sent NICK and USER and finished CAP negotiation. Returns the
    /// UID it signed in as, or `None` if it left or couldn't sign in.
    async fn register(&mut self) -> anyhow::Result<Option<String>> {
        loop {
            self.flush().await?;
            if self.wanted_nick.is_some() && self.got_user && !self.negotiating && self.sasl.is_none() {
                if self.account.is_none()
                    && let Some(password) = self.password.take()
                {
                    self.check_password(&password).await?;
                }
                if let Some(uid) = self.account.clone() {
                    return Ok(Some(uid));
                }
                self.reply(
                    "464",
                    &[],
                    "Password required: sign in with SASL PLAIN or a server password, using an IRC password \
                     from this server's admin",
                );
                self.fatal("Password required");
                return Ok(None);
            }
            let Some(raw) = self.reader.next_line().await? else { return Ok(None) };
            self.throttle(1.0).await;
            let Some(msg) = line::parse(&raw) else { continue };
            match msg.command.as_str() {
                "CAP" => self.cap(&msg),
                "AUTHENTICATE" => {
                    if self.authenticate(&msg).await? == Flow::Quit {
                        return Ok(None);
                    }
                }
                "PASS" => self.password = msg.param(0).map(str::to_owned),
                "NICK" => match msg.param(0) {
                    Some(nick) if !nick.is_empty() => self.wanted_nick = Some(nick.to_owned()),
                    _ => self.reply("431", &[], "No nickname given"),
                },
                "USER" => {
                    if msg.params.len() < 4 {
                        self.reply("461", &["USER"], "Not enough parameters");
                    } else {
                        self.got_user = true;
                    }
                }
                "PING" => self.pong(&msg),
                "PONG" => {}
                "QUIT" => return Ok(None),
                _ => self.reply("451", &[], "You have not registered"),
            }
        }
    }

    fn pong(&mut self, msg: &Message) {
        let server = self.server.clone();
        let line = Line::new(&server, "PONG").arg(&server).text(msg.param(0).unwrap_or(""));
        self.push(line);
    }

    fn cap(&mut self, msg: &Message) {
        let me = self.me();
        let sub = msg.param(0).unwrap_or("").to_ascii_uppercase();
        let registering = self.session == 0;
        match sub.as_str() {
            "LS" => {
                self.negotiating |= registering;
                if msg.param(1).and_then(|v| v.parse::<u32>().ok()).is_some_and(|v| v >= 302) {
                    self.cap_302 = true;
                    self.caps.insert("cap-notify");
                }
                let list: Vec<&str> =
                    CAPS.iter().map(|&c| if c == "sasl" && self.cap_302 { "sasl=PLAIN" } else { c }).collect();
                let line = Line::new(&self.server, "CAP").arg(&me).arg("LS").text(&list.join(" "));
                self.push(line);
            }
            "LIST" => {
                let mut list: Vec<&str> = self.caps.iter().copied().collect();
                list.sort_unstable();
                let line = Line::new(&self.server, "CAP").arg(&me).arg("LIST").text(&list.join(" "));
                self.push(line);
            }
            "REQ" => {
                self.negotiating |= registering;
                let requested = msg.param(1).unwrap_or("");
                let mut changes = Vec::new();
                for token in requested.split_whitespace() {
                    let (off, name) = match token.strip_prefix('-') {
                        Some(name) => (true, name),
                        None => (false, token),
                    };
                    match CAPS.iter().find(|&&c| c == name) {
                        Some(&cap) => changes.push((off, cap)),
                        None => {
                            changes.clear();
                            break;
                        }
                    }
                }
                let ack = !changes.is_empty();
                for (off, cap) in changes {
                    if off {
                        self.caps.remove(cap);
                    } else {
                        self.caps.insert(cap);
                    }
                }
                let line = Line::new(&self.server, "CAP").arg(&me).arg(if ack { "ACK" } else { "NAK" }).text(requested);
                self.push(line);
            }
            "END" => self.negotiating = false,
            _ => self.reply("410", &[&sub], "Invalid CAP command"),
        }
    }

    /// True if `password` is a current IRC password. Sets `account` if so.
    async fn check_password(&mut self, password: &str) -> anyhow::Result<bool> {
        if !super::may_send_password(self.secure, self.peer) {
            self.notice("This port doesn't take passwords. Connect with TLS instead.");
            return Ok(false);
        }
        // Accept `user:password` too, as some clients only have one field for it.
        let token = password.rsplit(':').next().unwrap_or("");
        match self.ctx.db.irc_login(token).await? {
            Some(uid) => {
                self.account = Some(uid);
                Ok(true)
            }
            None => {
                self.sasl_failures += 1;
                tracing::info!(peer = %self.peer, "IRC sign-in with an unknown password");
                Ok(false)
            }
        }
    }

    async fn authenticate(&mut self, msg: &Message) -> anyhow::Result<Flow> {
        let arg = msg.param(0).unwrap_or("");
        if self.account.is_some() {
            self.reply("907", &[], "You have already authenticated");
            return Ok(Flow::Continue);
        }
        let Some(mut buf) = self.sasl.take() else {
            if arg.eq_ignore_ascii_case("PLAIN") {
                self.sasl = Some(String::new());
                self.push(Line::new("", "AUTHENTICATE").arg("+").done());
            } else if arg == "*" {
                self.reply("906", &[], "SASL authentication aborted");
            } else {
                self.reply("908", &["PLAIN"], "are available SASL mechanisms");
                self.reply("904", &[], "SASL authentication failed");
            }
            return Ok(Flow::Continue);
        };
        if arg == "*" {
            self.reply("906", &[], "SASL authentication aborted");
            return Ok(Flow::Continue);
        }
        if arg != "+" {
            buf.push_str(arg);
        }
        if buf.len() > 1200 {
            self.reply("905", &[], "SASL message too long");
            return Ok(Flow::Continue);
        }
        if arg.len() == 400 {
            // More to come.
            self.sasl = Some(buf);
            return Ok(Flow::Continue);
        }
        let password = STANDARD.decode(buf.trim()).ok().and_then(|bytes| {
            let parts: Vec<&[u8]> = bytes.split(|&b| b == 0).collect();
            (parts.len() == 3).then(|| String::from_utf8_lossy(parts[2]).into_owned())
        });
        let ok = match password {
            Some(password) => self.check_password(&password).await?,
            None => false,
        };
        if ok {
            let account = self.account.clone().unwrap_or_default();
            let mask = Self::hostmask(&self.me(), &account);
            self.reply("900", &[&mask, &account], &format!("You are now logged in as {account}"));
            self.reply("903", &[], "SASL authentication successful");
        } else {
            self.reply("904", &[], "SASL authentication failed");
            if self.sasl_failures >= MAX_SASL_FAILURES {
                self.fatal("Too many failed sign-ins");
                return Ok(Flow::Quit);
            }
        }
        Ok(Flow::Continue)
    }

    /// Checks the identity may come in (not banned, security level high enough) and adds it to
    /// the hub alongside any other devices it's connected from. Returns its event queue.
    async fn admit(&mut self, uid: String) -> anyhow::Result<Option<(mpsc::UnboundedReceiver<ServerMsg>, ServerInfo)>> {
        let ctx = self.ctx.clone();
        let Some(profile) = ctx.db.irc_profile(&uid).await? else {
            self.fatal("Unknown identity");
            return Ok(None);
        };
        if let Some(reason) = profile.ban_reason {
            self.reply("465", &[], &format!("You are banned from this server: {reason}"));
            self.fatal(&format!("Banned: {reason}"));
            return Ok(None);
        }
        let known = profile.known;
        let (level, min) = (known.security_level, ctx.config().min_security_level);
        if level < min {
            // 0 is also what servers stored before they recorded levels.
            self.fatal(&if level == 0 {
                "Connect to this server once with the Fireside app first".to_owned()
            } else {
                format!(
                    "Your identity's security level ({level}) is below this server's minimum ({min}). Raise it \
                     with Improve in the Fireside app and connect there once"
                )
            });
            return Ok(None);
        }

        let groups = ctx.db.groups(&uid).await?;
        let session = ctx.hub.next_session_id();
        let me = UserInfo {
            session,
            uid: uid.clone(),
            nickname: known.nickname.clone(),
            avatar: known.avatar,
            groups: groups.clone(),
            voice_channel: None,
            voice: VoiceState::default(),
            security_level: level,
            profile: known.profile,
            public_key: ctx.db.user_public_key(&uid).await?.unwrap_or_default(),
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let max_clients = ctx.config().max_clients;
        // Announces the session to everyone too.
        let Ok(users) = ctx.hub.register(me.clone(), tx.clone(), None, max_clients) else {
            self.fatal("This server is full");
            return Ok(None);
        };
        // A ban that landed after the check above swept the sessions before this one registered.
        let banned = ctx.db.ban_reason(&uid).await;
        if !matches!(banned, Ok(None)) {
            if ctx.hub.remove(session).is_some() {
                ctx.hub.broadcast(&ServerMsg::UserLeft { session }, None);
            }
            if let Some(reason) = banned? {
                self.reply("465", &[], &format!("You are banned from this server: {reason}"));
                self.fatal("Banned");
            }
            return Ok(None);
        }
        self.session = session;
        self.uid = uid.clone();
        // Our view starts from the registration snapshot. Anything that changed since is already
        // queued and is applied on top, so nothing is lost or applied twice.
        self.users = users.into_iter().map(|u| (u.session, u)).collect();
        self.nicks = self.assign_nicks();
        let channels = ctx.db.channels().await?;
        self.chan_names = names::channel_names(&channels);
        self.channels = channels;
        let server = ctx.config().server_info();
        ctx.db.touch_user(&uid).await?;
        self.client = Some(Client::new(session, uid.clone(), tx, ctx.clone()));
        tracing::info!(peer = %self.peer, %uid, session, "{} connected over IRC", known.nickname);
        Ok(Some((rx, server)))
    }

    // ---- Signed in ----

    async fn serve(&mut self, rx: &mut mpsc::UnboundedReceiver<ServerMsg>) -> anyhow::Result<()> {
        let mut tick = tokio::time::interval(Duration::from_secs(15));
        loop {
            // A client that stops reading blocks this write; meanwhile the queue keeps filling, so
            // it's watched here too.
            let sendq_exceeded = tokio::select! {
                written = self.flush() => {
                    written?;
                    false
                }
                () = async {
                    while rx.len() <= MAX_SENDQ {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                } => true,
            };
            if sendq_exceeded {
                return Err(anyhow::anyhow!("SendQ exceeded"));
            }
            let flow = tokio::select! {
                line = self.reader.next_line() => match line? {
                    None => Flow::Quit,
                    Some(raw) => {
                        self.last_heard = Instant::now();
                        self.pinged = false;
                        self.command(&raw).await?
                    }
                },
                msg = rx.recv() => match msg {
                    None => Flow::Quit,
                    Some(_) if rx.len() > MAX_SENDQ => {
                        self.fatal("SendQ exceeded");
                        Flow::Quit
                    }
                    Some(msg) => self.event(msg).await?,
                },
                _ = tick.tick() => self.keepalive(),
            };
            if flow == Flow::Quit {
                return Ok(());
            }
        }
    }

    /// Hands a request to the same handler Fireside clients use. Replies and errors come back
    /// through the event queue.
    async fn fireside(&mut self, msg: ClientMsg) -> anyhow::Result<()> {
        if let Some(client) = self.client.as_mut() {
            client.handle(msg, &mut VecDeque::new()).await?;
            self.own_sent.extend(client.take_sent_texts());
        }
        Ok(())
    }

    fn my_info(&self) -> Option<&UserInfo> {
        self.users.get(&self.session)
    }

    fn is_admin(&self) -> bool {
        self.my_info().is_some_and(UserInfo::is_admin)
    }

    fn channel(&self, id: ChannelId) -> Option<&Channel> {
        self.channels.iter().find(|c| c.id == id)
    }

    fn channel_by_name(&self, name: &str) -> Option<ChannelId> {
        let name = fold(name);
        self.chan_names.iter().find(|(_, n)| fold(n) == name).map(|(id, _)| *id)
    }

    /// The UID of whoever has this IRC nickname.
    fn uid_by_nick(&self, nick: &str) -> Option<String> {
        let nick = fold(nick);
        self.nicks.iter().find(|(_, n)| fold(n) == nick).map(|(uid, _)| uid.clone())
    }

    /// A session of whoever has this IRC nickname, to name them in a Fireside request (which
    /// acts on the whole person).
    fn session_by_nick(&self, nick: &str) -> Option<SessionId> {
        self.uid_by_nick(nick).and_then(|uid| self.person(&uid).map(|u| u.session))
    }

    /// Text channels this connection is in, in sidebar order.
    fn joined(&self) -> Vec<(ChannelId, String)> {
        self.channels
            .iter()
            .filter(|c| !self.parted.contains(&c.id))
            .filter_map(|c| self.chan_names.get(&c.id).map(|n| (c.id, n.clone())))
            .collect()
    }

    async fn command(&mut self, raw: &str) -> anyhow::Result<Flow> {
        let Some(msg) = line::parse(raw) else { return Ok(Flow::Continue) };
        let cost = if matches!(msg.command.as_str(), "PRIVMSG" | "NOTICE") { MESSAGE_COST } else { 1.0 };
        self.throttle(cost).await;
        match msg.command.as_str() {
            "PING" => self.pong(&msg),
            "PONG" | "TAGMSG" => {}
            "QUIT" => {
                self.fatal("Quit");
                return Ok(Flow::Quit);
            }
            "CAP" => self.cap(&msg),
            "PRIVMSG" => self.privmsg(&msg, false).await?,
            "NOTICE" => self.privmsg(&msg, true).await?,
            "JOIN" => self.join(&msg).await?,
            "PART" => self.part(&msg),
            "NAMES" => self.names_cmd(&msg),
            "TOPIC" => self.topic(&msg).await?,
            "LIST" => self.list(),
            "WHO" => self.who(&msg),
            "WHOIS" => self.whois(&msg),
            "MODE" => self.mode(&msg).await?,
            "KICK" => self.kick(&msg).await?,
            "NICK" => self.nick(&msg).await?,
            "SETNAME" => self.setname(&msg).await?,
            "AWAY" => {
                // Fireside has no away status, so it isn't shared.
                if msg.param(0).is_some_and(|m| !m.is_empty()) {
                    self.reply("306", &[], "You have been marked as being away");
                } else {
                    self.reply("305", &[], "You are no longer marked as being away");
                }
            }
            "MOTD" => self.motd(),
            "LUSERS" => self.lusers(),
            "ISON" => {
                let wanted = msg.params.join(" ");
                let present: Vec<String> = wanted
                    .split_whitespace()
                    .filter_map(|n| self.uid_by_nick(n).and_then(|uid| self.nicks.get(&uid).cloned()))
                    .collect();
                self.reply("303", &[], &present.join(" "));
            }
            "USERHOST" => {
                let found: Vec<String> = msg
                    .params
                    .iter()
                    .take(5)
                    .filter_map(|n| self.uid_by_nick(n))
                    .map(|uid| format!("{}=+{IDENT}@{uid}", self.nicks[&uid]))
                    .collect();
                self.reply("302", &[], &found.join(" "));
            }
            "VERSION" => {
                let server = self.server.clone();
                self.reply("351", &[VERSION, &server], "Fireside IRC gateway");
            }
            "USER" | "PASS" => self.reply("462", &[], "You may not reregister"),
            "AUTHENTICATE" => self.reply("907", &[], "You have already authenticated"),
            other => {
                let other = other.to_owned();
                self.reply("421", &[&other], "Unknown command");
            }
        }
        Ok(Flow::Continue)
    }

    // ---- Fireside events ----

    async fn event(&mut self, msg: ServerMsg) -> anyhow::Result<Flow> {
        match msg {
            // Someone's other devices come and go without a JOIN or QUIT: IRC sees the person.
            ServerMsg::UserJoined(user) => {
                let (uid, before) = (user.uid.clone(), self.person_state(&user.uid));
                self.users.insert(user.session, user);
                self.refresh_nicks();
                self.person_changed(&uid, before);
            }
            ServerMsg::UserLeft { session } => {
                if let Some(user) = self.users.remove(&session) {
                    let gone = self.person(&user.uid).is_none();
                    if gone {
                        let nick = self.nicks.remove(&user.uid).unwrap_or_else(|| names::sanitize_nick(&user.nickname));
                        if !self.joined().is_empty() {
                            let line = Line::new(&Self::hostmask(&nick, &user.uid), "QUIT").text("Left the server");
                            self.push(line);
                        }
                    }
                    let before = (!gone).then(|| (user.is_admin(), user.nickname.clone()));
                    self.refresh_nicks();
                    self.person_changed(&user.uid, before);
                }
            }
            ServerMsg::UserUpdated(user) => {
                let (uid, before) = (user.uid.clone(), self.person_state(&user.uid));
                self.users.insert(user.session, user);
                self.refresh_nicks();
                self.person_changed(&uid, before);
            }
            ServerMsg::Text(message) => self.text(&message, None),
            ServerMsg::ChannelsUpdated(channels) => self.channels_updated(channels).await?,
            ServerMsg::Kicked { reason, banned } => {
                self.fatal(&if banned { format!("Banned: {reason}") } else { reason });
                return Ok(Flow::Quit);
            }
            ServerMsg::Error { message } => self.notice(&message),
            ServerMsg::TextTooSoon { channel, retry_after_ms, reason } => {
                let chan = self.chan_names.get(&channel).cloned().unwrap_or_else(|| "*".to_owned());
                let secs = retry_after_ms.div_ceil(1000).max(1);
                let why = match reason {
                    TextLimit::SlowMode => format!("Slow mode is on: you can send again in {secs}s"),
                    TextLimit::Flood => format!("You're sending messages too quickly: wait {secs}s"),
                };
                self.reply("404", &[&chan], &why);
            }
            // IRC sessions start from the registration snapshot instead of a Welcome.
            ServerMsg::Welcome { .. }
            | ServerMsg::Rejected(_)
            | ServerMsg::History { .. }
            | ServerMsg::NeedImage { .. }
            | ServerMsg::Image { .. }
            | ServerMsg::ImageUnavailable { .. }
            | ServerMsg::ServerUpdated(_)
            | ServerMsg::CategoriesUpdated(_)
            | ServerMsg::KnownUser(_)
            | ServerMsg::UserUnknown { .. }
            | ServerMsg::GifSearch(_)
            | ServerMsg::ScreenShares(_)
            | ServerMsg::ScreenShareAccepted { .. }
            | ServerMsg::ScreenShareStopped { .. }
            | ServerMsg::KeyframeRequested
            | ServerMsg::ScreenShareLimits(_)
            // Direct messages are end-to-end encrypted, so only the app can read them. They stay
            // queued until it connects.
            | ServerMsg::DirectMessages(_)
            | ServerMsg::DmStored { .. }
            | ServerMsg::DmRejected { .. }
            // Typing notices only show in the app.
            | ServerMsg::Typing { .. }
            // IRC sessions are never in voice.
            | ServerMsg::VoiceMovedElsewhere { .. } => {}
        }
        Ok(Flow::Continue)
    }

    async fn welcome(&mut self, server: &ServerInfo) -> anyhow::Result<()> {
        let me = self.me();
        let mask = self.mask_of(&self.uid);
        let host = self.server.clone();
        self.reply("001", &[], &format!("Welcome to {}, {mask}", server.name));
        self.reply("002", &[], &format!("Your host is {host}, running {VERSION}"));
        self.reply("003", &[], "This server is a Fireside server with an IRC gateway");
        let line = self.num("004").arg(&host).arg(VERSION).arg("i").arg("bnot").arg("bo").done();
        self.push(line);
        let network: String = server
            .name
            .chars()
            .filter(|c| !c.is_control())
            .map(|c| if c.is_whitespace() || c == ',' { '-' } else { c })
            .collect();
        let tokens = [
            "AWAYLEN=200".to_owned(),
            "CASEMAPPING=ascii".to_owned(),
            "CHANLIMIT=#:".to_owned(),
            "CHANMODES=b,,,nt".to_owned(),
            "CHANNELLEN=64".to_owned(),
            "CHANTYPES=#".to_owned(),
            "MODES=4".to_owned(),
            format!("NETWORK={network}"),
            "NICKLEN=64".to_owned(),
            "PREFIX=(o)@".to_owned(),
            "TARGMAX=JOIN:,KICK:1,NAMES:1,NOTICE:4,PART:,PRIVMSG:4,WHOIS:1".to_owned(),
            format!("TOPICLEN={}", fireside_proto::MAX_TOPIC_CHARS),
            "UTF8ONLY".to_owned(),
        ];
        let tokens: Vec<&str> = tokens.iter().map(String::as_str).collect();
        self.reply("005", &tokens, "are supported by this server");
        self.lusers();
        self.motd();
        self.notice(
            "This is a Fireside server. Its text channels are all here; voice, images and direct messages need \
             the Fireside app.",
        );
        if let Some(wanted) = self.wanted_nick.clone()
            && fold(&wanted) != fold(&me)
        {
            self.notice(&format!(
                "Your nickname here is {me}, from your Fireside profile. /nick changes it everywhere."
            ));
        }
        for (id, _) in self.joined() {
            self.join_channel(id, true).await?;
        }
        Ok(())
    }

    /// Everyone's IRC nickname, by UID.
    fn assign_nicks(&self) -> HashMap<String, String> {
        // Nicknames come from each person's first session, like everything else about them.
        let people = self.people();
        names::assign_nicks(people.iter().map(|u| (u.session, u.uid.as_str(), u.nickname.as_str())))
    }

    /// Announces a change to someone already here: MODE when they became or stopped being an
    /// admin, SETNAME when their Fireside nickname changed. `before` is what
    /// [`Self::person_state`] said before the change.
    fn person_changed(&mut self, uid: &str, before: Option<(bool, String)>) {
        let (Some((was_admin, old_name)), Some((admin, name))) = (before, self.person_state(uid)) else { return };
        if was_admin != admin {
            let nick = self.nick_of(uid);
            let change = if admin { "+o" } else { "-o" };
            for (_, chan) in self.joined() {
                let line = Line::new(&self.server, "MODE").arg(&chan).arg(change).arg(&nick).done();
                self.push(line);
            }
        }
        if old_name != name && self.has("setname") {
            let line = Line::new(&self.mask_of(uid), "SETNAME").text(&name);
            self.push(line);
        }
    }

    /// Recomputes everyone's IRC nickname and announces what changed: NICK for renames, JOIN for
    /// people who arrived.
    fn refresh_nicks(&mut self) {
        let new = self.assign_nicks();
        let old = std::mem::replace(&mut self.nicks, new);
        let joined = self.joined();
        let uids: Vec<String> = self.people().iter().map(|u| u.uid.clone()).collect();
        for uid in uids {
            let nick = self.nicks[&uid].clone();
            match old.get(&uid) {
                Some(before) if *before != nick => {
                    if uid == self.uid || !joined.is_empty() {
                        let line = Line::new(&Self::hostmask(before, &uid), "NICK").text(&nick);
                        self.push(line);
                    }
                }
                Some(_) => {}
                None if uid != self.uid => {
                    let admin = self.person(&uid).is_some_and(UserInfo::is_admin);
                    for (_, chan) in &joined {
                        let line = self.join_line(&uid, chan);
                        self.push(line);
                        if admin {
                            let line = Line::new(&self.server, "MODE").arg(chan).arg("+o").arg(&nick).done();
                            self.push(line);
                        }
                    }
                }
                None => {}
            }
        }
    }

    fn join_line(&self, uid: &str, chan: &str) -> String {
        let line = Line::new(&self.mask_of(uid), "JOIN").arg(chan);
        match self.person(uid) {
            Some(user) if self.has("extended-join") => line.arg(&user.uid).text(&user.nickname),
            _ => line.done(),
        }
    }

    async fn join_channel(&mut self, id: ChannelId, replay: bool) -> anyhow::Result<()> {
        let Some(name) = self.chan_names.get(&id).cloned() else { return Ok(()) };
        self.parted.remove(&id);
        let line = self.join_line(&self.uid, &name);
        self.push(line);
        let topic = self.channel(id).map(|c| c.topic.clone()).unwrap_or_default();
        if !topic.is_empty() {
            self.reply("332", &[&name], &topic);
        }
        self.names(id);
        if replay {
            self.replay(id).await?;
        }
        Ok(())
    }

    fn names(&mut self, id: ChannelId) {
        let Some(name) = self.chan_names.get(&id).cloned() else { return };
        let mut entries: Vec<String> = self
            .people()
            .into_iter()
            .map(|u| {
                let nick = &self.nicks[&u.uid];
                let who = if self.has("userhost-in-names") { Self::hostmask(nick, &u.uid) } else { nick.clone() };
                if u.is_admin() { format!("@{who}") } else { who }
            })
            .collect();
        entries.sort_by_key(|e| fold(e.trim_start_matches('@')));
        let mut chunk = String::new();
        for entry in entries {
            if !chunk.is_empty() && chunk.len() + entry.len() > 380 {
                let full = std::mem::take(&mut chunk);
                self.reply("353", &["=", &name], &full);
            }
            if !chunk.is_empty() {
                chunk.push(' ');
            }
            chunk.push_str(&entry);
        }
        if !chunk.is_empty() {
            self.reply("353", &["=", &name], &chunk);
        }
        self.reply("366", &[&name], "End of /NAMES list");
    }

    /// Recent messages for a channel just joined, with their original timestamps. Skipped for
    /// clients without `server-time`, which would show old messages as new ones.
    async fn replay(&mut self, id: ChannelId) -> anyhow::Result<()> {
        let n = self.ctx.config().irc.history_on_join;
        if n == 0 || !self.has("server-time") {
            return Ok(());
        }
        let mut messages = self.ctx.db.history(id).await?;
        messages.drain(..messages.len().saturating_sub(n));
        let (Some(oldest), Some(newest)) = (messages.first(), messages.last()) else { return Ok(()) };
        self.replayed.insert(id, (oldest.id, newest.id));
        let chan = self.chan_names.get(&id).cloned().unwrap_or_default();
        let batch = self.has("batch").then(|| {
            self.next_batch += 1;
            format!("h{}", self.next_batch)
        });
        if let Some(batch) = &batch {
            let line = Line::new(&self.server, "BATCH").arg(&format!("+{batch}")).arg("chathistory").arg(&chan).done();
            self.push(line);
        }
        for message in &messages {
            self.text(message, Some(batch.as_deref().unwrap_or("")));
        }
        if let Some(batch) = &batch {
            let line = Line::new(&self.server, "BATCH").arg(&format!("-{batch}")).done();
            self.push(line);
        }
        Ok(())
    }

    /// Someone's IRC nickname from their UID, or a stand-in for people who've left.
    fn author_nick(&self, uid: &str, nickname: &str) -> String {
        if let Some(nick) = self.nicks.get(uid) {
            return nick.clone();
        }
        let base = names::sanitize_nick(nickname);
        if self.nicks.values().any(|n| fold(n) == fold(&base)) {
            let short: String = uid.chars().take(4).collect();
            format!("{base}|{short}")
        } else {
            base
        }
    }

    /// A Fireside message as PRIVMSG lines. `replay` is `Some(batch)` for history ("" if the
    /// client has no batches).
    fn text(&mut self, message: &TextMessage, replay: Option<&str>) {
        let Some(chan) = self.chan_names.get(&message.channel).cloned() else { return };
        if self.parted.contains(&message.channel) {
            return;
        }
        if replay.is_none()
            && self
                .replayed
                .get(&message.channel)
                .is_some_and(|&(oldest, newest)| (oldest..=newest).contains(&message.id))
        {
            return;
        }
        // Our own messages come back only as an echo, if the client wants one. Messages from our
        // identity's other devices (the app on a phone, say) always show, as from us.
        if replay.is_none() && self.own_sent.remove(&message.id) && !self.has("echo-message") {
            return;
        }
        let nick = self.author_nick(&message.author_uid, &message.author_nickname);
        let source = Self::hostmask(&nick, &message.author_uid);
        let budget = line::MAX_OUTPUT.saturating_sub(source.len() + chan.len() + 14);
        let time = text::server_time(message.sent_at);
        let msgid = message.id.to_string();
        let mut first = true;
        for piece in text::to_irc(&message.body) {
            for chunk in text::split(&piece, budget) {
                let mut line = Line::new(&source, "PRIVMSG");
                if self.has("server-time") {
                    line = line.tag("time", &time);
                }
                if first && self.has("message-tags") {
                    line = line.tag("msgid", &msgid);
                }
                if self.has("account-tag") {
                    line = line.tag("account", &message.author_uid);
                }
                if let Some(batch) = replay.filter(|b| !b.is_empty()) {
                    line = line.tag("batch", batch);
                }
                let line = line.arg(&chan).text(chunk);
                self.push(line);
                first = false;
            }
        }
    }

    async fn channels_updated(&mut self, channels: Vec<Channel>) -> anyhow::Result<()> {
        let old_names = std::mem::replace(&mut self.chan_names, names::channel_names(&channels));
        let old_channels = std::mem::replace(&mut self.channels, channels);
        let me = self.mask_of(&self.uid);
        let mut rejoin = Vec::new();
        for (id, old_name) in &old_names {
            let here = !self.parted.contains(id);
            match self.chan_names.get(id).cloned() {
                None => {
                    if here {
                        let line = Line::new(&me, "PART").arg(old_name).text("This channel was deleted");
                        self.push(line);
                    }
                    self.parted.remove(id);
                }
                Some(new_name) if new_name != *old_name => {
                    if here {
                        let line = Line::new(&me, "PART").arg(old_name).text(&format!("Renamed to {new_name}"));
                        self.push(line);
                        rejoin.push(*id);
                    }
                }
                Some(name) => {
                    let before = old_channels.iter().find(|c| c.id == *id).map(|c| c.topic.as_str());
                    let after = self.channel(*id).map(|c| c.topic.clone()).unwrap_or_default();
                    if here && before != Some(after.as_str()) {
                        let line = Line::new(&self.server, "TOPIC").arg(&name).text(&after);
                        self.push(line);
                    }
                }
            }
        }
        for id in rejoin {
            self.join_channel(id, false).await?;
        }
        // New channels: everyone is in every channel, so join them.
        let added: Vec<ChannelId> = self
            .channels
            .iter()
            .map(|c| c.id)
            .filter(|id| self.chan_names.contains_key(id) && !old_names.contains_key(id))
            .collect();
        for id in added {
            self.join_channel(id, true).await?;
        }
        Ok(())
    }

    // ---- IRC commands ----

    async fn privmsg(&mut self, msg: &Message, quiet: bool) -> anyhow::Result<()> {
        let Some(targets) = msg.param(0) else {
            if !quiet {
                self.reply("411", &[], "No recipient given (PRIVMSG)");
            }
            return Ok(());
        };
        let text = msg.param(1).unwrap_or("");
        if text.is_empty() {
            if !quiet {
                self.reply("412", &[], "No text to send");
            }
            return Ok(());
        }
        let body = match text::action(text) {
            Some(action) if !action.trim().is_empty() => format!("*{}*", text::from_irc(action).trim()),
            Some(_) => return Ok(()),
            None if text::is_ctcp(text) => return Ok(()),
            None => text::from_irc(text),
        };
        for target in targets.split(',').take(4) {
            if target.starts_with('#') {
                match self.channel_by_name(target) {
                    None if !quiet => self.reply("403", &[target], "No such channel"),
                    None => {}
                    Some(id) if self.parted.contains(&id) => {
                        if !quiet {
                            self.reply("404", &[target], "Cannot send to channel (join it first)");
                        }
                    }
                    Some(id) => self.fireside(ClientMsg::SendText { channel: id, body: body.clone() }).await?,
                }
            } else if self.uid_by_nick(target).is_some() {
                if !quiet {
                    self.notice("Direct messages aren't available over IRC yet. Use a channel or the Fireside app.");
                }
            } else if !quiet {
                self.reply("401", &[target], "No such nick/channel");
            }
        }
        Ok(())
    }

    async fn join(&mut self, msg: &Message) -> anyhow::Result<()> {
        let Some(targets) = msg.param(0) else {
            self.reply("461", &["JOIN"], "Not enough parameters");
            return Ok(());
        };
        if targets == "0" {
            let me = self.mask_of(&self.uid);
            for (id, chan) in self.joined() {
                let line = Line::new(&me, "PART").arg(&chan).done();
                self.push(line);
                self.parted.insert(id);
            }
            return Ok(());
        }
        for target in targets.split(',') {
            match self.channel_by_name(target) {
                None => self.reply("403", &[target], "No such channel (IRC can't create channels here)"),
                Some(id) if self.parted.contains(&id) => self.join_channel(id, true).await?,
                Some(_) => {}
            }
        }
        Ok(())
    }

    fn part(&mut self, msg: &Message) {
        let Some(targets) = msg.param(0) else {
            self.reply("461", &["PART"], "Not enough parameters");
            return;
        };
        let me = self.mask_of(&self.uid);
        for target in targets.split(',') {
            match self.channel_by_name(target) {
                None => self.reply("403", &[target], "No such channel"),
                Some(id) if self.parted.contains(&id) => self.reply("442", &[target], "You're not on that channel"),
                Some(id) => {
                    let chan = self.chan_names[&id].clone();
                    let line = match msg.param(1) {
                        Some(reason) => Line::new(&me, "PART").arg(&chan).text(reason),
                        None => Line::new(&me, "PART").arg(&chan).done(),
                    };
                    self.push(line);
                    self.parted.insert(id);
                }
            }
        }
    }

    fn names_cmd(&mut self, msg: &Message) {
        let Some(targets) = msg.param(0) else {
            self.reply("366", &["*"], "End of /NAMES list");
            return;
        };
        for target in targets.split(',') {
            match self.channel_by_name(target) {
                Some(id) => self.names(id),
                None => self.reply("366", &[target], "End of /NAMES list"),
            }
        }
    }

    async fn topic(&mut self, msg: &Message) -> anyhow::Result<()> {
        let Some(target) = msg.param(0) else {
            self.reply("461", &["TOPIC"], "Not enough parameters");
            return Ok(());
        };
        let Some(channel) = self.channel_by_name(target).and_then(|id| self.channel(id)).cloned() else {
            self.reply("403", &[target], "No such channel");
            return Ok(());
        };
        let chan = self.chan_names[&channel.id].clone();
        match msg.param(1) {
            None if channel.topic.is_empty() => self.reply("331", &[&chan], "No topic is set"),
            None => self.reply("332", &[&chan], &channel.topic),
            Some(_) if !self.is_admin() => self.reply("482", &[&chan], "Only admins can change the topic"),
            Some(topic) => {
                let topic = text::from_irc(topic);
                self.fireside(ClientMsg::Admin(AdminAction::UpdateChannel {
                    channel: channel.id,
                    name: channel.name,
                    voice: channel.voice,
                    topic,
                    slow_mode_secs: channel.slow_mode_secs,
                }))
                .await?;
            }
        }
        Ok(())
    }

    fn list(&mut self) {
        self.reply("321", &["Channel"], "Users  Name");
        let count = self.people().len().to_string();
        let rows: Vec<(String, String)> = self
            .channels
            .iter()
            .filter(|c| c.kind == ChannelKind::Text)
            .filter_map(|c| self.chan_names.get(&c.id).map(|n| (n.clone(), c.topic.clone())))
            .collect();
        for (chan, topic) in rows {
            self.reply("322", &[&chan, &count], &topic);
        }
        self.reply("323", &[], "End of /LIST");
    }

    fn who(&mut self, msg: &Message) {
        let mask = msg.param(0).unwrap_or("*").to_owned();
        let everyone: Vec<String> = self.people().iter().map(|u| u.uid.clone()).collect();
        let (chan, uids): (String, Vec<String>) = if mask.starts_with('#') {
            match self.channel_by_name(&mask) {
                Some(id) => (self.chan_names[&id].clone(), everyone),
                None => (mask.clone(), Vec::new()),
            }
        } else {
            let all = mask == "*" || mask == "0";
            let uids = everyone
                .into_iter()
                .filter(|uid| {
                    all || names::mask_matches(&mask, &self.nicks[uid])
                        || names::mask_matches(&mask, &self.mask_of(uid))
                })
                .collect();
            ("*".to_owned(), uids)
        };
        let server = self.server.clone();
        for uid in uids {
            let Some(user) = self.person(&uid) else { continue };
            let (nick, realname) = (self.nicks[&uid].clone(), user.nickname.clone());
            let flags = if user.is_admin() { "H@" } else { "H" };
            self.reply("352", &[&chan, IDENT, &uid, &server, &nick, flags], &format!("0 {realname}"));
        }
        self.reply("315", &[&mask], "End of /WHO list");
    }

    fn whois(&mut self, msg: &Message) {
        let Some(target) = msg.params.last().cloned() else {
            self.reply("431", &[], "No nickname given");
            return;
        };
        let nick = target.split(',').next().unwrap_or("").to_owned();
        let Some(uid) = self.uid_by_nick(&nick) else {
            self.reply("401", &[&nick], "No such nick/channel");
            self.reply("318", &[&nick], "End of /WHOIS list");
            return;
        };
        let Some(user) = self.person(&uid).cloned() else { return };
        let nick = self.nicks[&uid].clone();
        let sessions: Vec<UserInfo> = self.users.values().filter(|u| u.uid == uid).cloned().collect();
        let server = self.server.clone();
        self.reply("311", &[&nick, IDENT, &user.uid, "*"], &user.nickname);
        let prefix = if user.is_admin() { "@" } else { "" };
        let chans: Vec<String> =
            self.channels.iter().filter_map(|c| self.chan_names.get(&c.id)).map(|n| format!("{prefix}{n}")).collect();
        let mut chunk = String::new();
        for chan in chans {
            if !chunk.is_empty() && chunk.len() + chan.len() > 380 {
                let full = std::mem::take(&mut chunk);
                self.reply("319", &[&nick], &full);
            }
            if !chunk.is_empty() {
                chunk.push(' ');
            }
            chunk.push_str(&chan);
        }
        if !chunk.is_empty() {
            self.reply("319", &[&nick], &chunk);
        }
        self.reply("312", &[&nick, &server], "Fireside");
        if user.is_admin() {
            self.reply("313", &[&nick], "is a server admin");
        }
        self.reply("330", &[&nick, &user.uid], "is logged in as");
        let irc = sessions.iter().filter(|u| self.ctx.hub.is_irc(u.session)).count();
        let how = match (sessions.len() - irc, irc) {
            (0, _) => "is connected over IRC".to_owned(),
            (1, 0) => "is using the Fireside app".to_owned(),
            (app, 0) => format!("is using the Fireside app on {app} devices"),
            (1, _) => "is using the Fireside app, and IRC".to_owned(),
            (app, _) => format!("is using the Fireside app on {app} devices, and IRC"),
        };
        self.reply("320", &[&nick], &how);
        let in_voice = sessions.iter().find(|u| u.voice_channel.is_some());
        if let Some((voice, state)) =
            in_voice.and_then(|u| Some((self.channel(u.voice_channel?)?.name.clone(), u.voice)))
        {
            let state = match state {
                v if v.deafened() => " (deafened)",
                v if v.silenced() => " (muted)",
                _ => "",
            };
            self.reply("320", &[&nick], &format!("is in voice channel {voice}{state}"));
        }
        self.reply("318", &[&nick], "End of /WHOIS list");
    }

    async fn mode(&mut self, msg: &Message) -> anyhow::Result<()> {
        let Some(target) = msg.param(0).map(str::to_owned) else {
            self.reply("461", &["MODE"], "Not enough parameters");
            return Ok(());
        };
        if !target.starts_with('#') {
            if fold(&target) == fold(&self.me()) {
                // Modes on yourself (+i, +w, ...) don't mean anything here.
                if msg.param(1).is_none() {
                    let line = self.num("221").arg("+").done();
                    self.push(line);
                }
            } else if self.uid_by_nick(&target).is_some() {
                self.reply("502", &[], "Can't change mode for other users");
            } else {
                self.reply("401", &[&target], "No such nick/channel");
            }
            return Ok(());
        }
        let Some(id) = self.channel_by_name(&target) else {
            self.reply("403", &[&target], "No such channel");
            return Ok(());
        };
        let chan = self.chan_names[&id].clone();
        let Some(modes) = msg.param(1) else {
            let line = self.num("324").arg(&chan).arg("+nt").done();
            self.push(line);
            return Ok(());
        };
        let mut args = msg.params.iter().skip(2);
        let mut adding = true;
        let mut listed = false;
        // MODES=4 in ISUPPORT: at most four mode letters per command, the rest are ignored.
        for c in modes.chars().scan(0, |letters, c| {
            if !matches!(c, '+' | '-') {
                *letters += 1;
            }
            (*letters <= 4).then_some(c)
        }) {
            match c {
                '+' => adding = true,
                '-' => adding = false,
                'b' => match args.next() {
                    None if listed => {}
                    None => {
                        listed = true;
                        self.ban_list(&chan).await?;
                    }
                    Some(_) if !self.is_admin() => self.reply("482", &[&chan], "Only admins can ban"),
                    Some(mask) if adding => self.ban(mask).await?,
                    Some(mask) => self.unban(mask).await?,
                },
                'o' | 'v' => {
                    args.next();
                    self.reply("482", &[&chan], "Admin rights come from privilege keys, not channel modes");
                }
                'n' | 't' => {}
                other => self.reply("472", &[&other.to_string()], "is an unknown mode char to me"),
            }
        }
        Ok(())
    }

    async fn ban_list(&mut self, chan: &str) -> anyhow::Result<()> {
        for (uid, _, _) in self.ctx.db.banned().await? {
            let line = self.num("367").arg(chan).arg(&format!("*!*@{uid}")).done();
            self.push(line);
        }
        self.reply("368", &[chan], "End of channel ban list");
        Ok(())
    }

    /// `MODE #any +b mask`: bans every connected identity the mask matches, or an absent one by
    /// `*!*@<UID>`. Bans are server-wide, like Fireside's.
    async fn ban(&mut self, mask: &str) -> anyhow::Result<()> {
        let mask = if mask.contains(['!', '@']) { mask.to_owned() } else { format!("{mask}!*@*") };
        let me = self.me();
        // One ban per person: the server bans their identity, which removes all of its sessions.
        let targets: Vec<SessionId> = self
            .people()
            .into_iter()
            .filter(|u| u.uid != self.uid && names::mask_matches(&mask, &self.mask_of(&u.uid)))
            .map(|u| u.session)
            .collect();
        if !targets.is_empty() {
            for session in targets {
                let reason = format!("banned by {me}");
                self.fireside(ClientMsg::Admin(AdminAction::Ban { session, reason })).await?;
            }
            return Ok(());
        }
        let uid = mask.rsplit('@').next().unwrap_or("");
        if !uid.is_empty() && !uid.contains(['*', '?']) && uid != self.uid {
            let known = self.ctx.db.find_users(uid).await?.into_iter().find(|(u, _)| u == uid);
            if let Some((uid, nickname)) = known {
                self.ctx.db.ban(&uid, &format!("banned by {me}")).await?;
                tracing::info!(by = %self.uid, %uid, "banned over IRC");
                self.notice(&format!("Banned {nickname} ({uid})."));
                return Ok(());
            }
        }
        self.notice(&format!("Nobody connected matches {mask}. To ban someone who isn't here, use *!*@<their UID>."));
        Ok(())
    }

    async fn unban(&mut self, mask: &str) -> anyhow::Result<()> {
        let uid = mask.rsplit('@').next().unwrap_or(mask);
        if self.ctx.db.unban(uid).await? {
            tracing::info!(by = %self.uid, %uid, "unbanned over IRC");
            self.notice(&format!("Lifted the ban on {uid}."));
        } else {
            self.notice(&format!("There's no ban on {mask}. Bans are by identity: *!*@<UID> (see MODE #channel +b)."));
        }
        Ok(())
    }

    async fn kick(&mut self, msg: &Message) -> anyhow::Result<()> {
        let (Some(chan), Some(targets)) = (msg.param(0), msg.param(1)) else {
            self.reply("461", &["KICK"], "Not enough parameters");
            return Ok(());
        };
        if !self.is_admin() {
            self.reply("482", &[chan], "Only admins can kick");
            return Ok(());
        }
        let reason = msg.param(2).unwrap_or("").to_owned();
        for target in targets.split(',') {
            match self.session_by_nick(target) {
                None => self.reply("401", &[target], "No such nick/channel"),
                Some(_) if self.uid_by_nick(target).as_deref() == Some(self.uid.as_str()) => {
                    self.notice("You can't kick yourself.")
                }
                // Fireside kicks are from the whole server, so this is too.
                Some(session) => {
                    self.fireside(ClientMsg::Admin(AdminAction::Kick { session, reason: reason.clone() })).await?
                }
            }
        }
        Ok(())
    }

    async fn nick(&mut self, msg: &Message) -> anyhow::Result<()> {
        let Some(new) = msg.param(0).filter(|n| !n.is_empty()) else {
            self.reply("431", &[], "No nickname given");
            return Ok(());
        };
        if new == self.me() {
            return Ok(());
        }
        if !names::valid_nick(new) || new.chars().count() > MAX_NICKNAME_CHARS {
            self.reply("432", &[new], "Erroneous nickname");
            return Ok(());
        }
        let wanted = fold(new);
        let taken = self.people().into_iter().any(|u| {
            u.uid != self.uid
                && (fold(&self.nicks[&u.uid]) == wanted || fold(&names::sanitize_nick(&u.nickname)) == wanted)
        });
        if taken {
            self.reply("433", &[new], "Nickname is already in use");
            return Ok(());
        }
        let (avatar, profile) = self.my_info().map(|u| (u.avatar, u.profile.clone())).unwrap_or_default();
        self.fireside(ClientMsg::SetProfile { nickname: new.to_owned(), avatar, profile }).await
    }

    /// SETNAME changes the Fireside nickname (the "real name" here), which may have spaces.
    async fn setname(&mut self, msg: &Message) -> anyhow::Result<()> {
        let Some(name) = msg.param(0).filter(|n| !n.trim().is_empty()) else {
            self.reply("461", &["SETNAME"], "Not enough parameters");
            return Ok(());
        };
        let (avatar, profile) = self.my_info().map(|u| (u.avatar, u.profile.clone())).unwrap_or_default();
        self.fireside(ClientMsg::SetProfile { nickname: name.to_owned(), avatar, profile }).await
    }

    fn motd(&mut self) {
        let motd = self.ctx.config().motd.clone();
        if motd.trim().is_empty() {
            self.reply("422", &[], "MOTD File is missing");
            return;
        }
        let server = self.server.clone();
        self.reply("375", &[], &format!("- {server} Message of the day -"));
        for line in motd.lines() {
            self.reply("372", &[], &format!("- {line}"));
        }
        self.reply("376", &[], "End of /MOTD command");
    }

    fn lusers(&mut self) {
        let n = self.people().len();
        self.reply("251", &[], &format!("There are {n} users and 0 invisible on 1 servers"));
        let channels = self.chan_names.len().to_string();
        self.reply("254", &[&channels], "channels formed");
        self.reply("255", &[], &format!("I have {n} clients and 0 servers"));
    }
}
