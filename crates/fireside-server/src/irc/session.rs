//! One IRC connection: registration (CAP, SASL, NICK/USER), then IRC commands in and Fireside
//! events out.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use fireside_proto::automod::HeldOutcome;
use fireside_proto::integration::author_kind;
use fireside_proto::{
    AdminAction, Channel, ChannelId, ChannelKind, ClientMsg, IDLE_AFTER_SECS, MAX_NICKNAME_CHARS, MAX_TEXT_LEN,
    MessageId, Permissions, Presence, Reply, Role, ServerInfo, ServerMsg, SessionId, TextLimit, TextMessage, UserInfo,
    VoiceState, channel_link, mention, timeouts,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::mpsc;

use super::command::Command;
use super::line::{self, Line, LineReader, Message};
use super::names::{self, fold};
use super::store::{Pos, Stored};
use super::{Note, Target, text};
use crate::conn::Client;
use crate::outbox::{self, Receiver};
use crate::{Ctx, bans};

const VERSION: &str = concat!("fireside-server-", env!("CARGO_PKG_VERSION"));
const REGISTRATION_TIMEOUT: Duration = Duration::from_secs(30);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Quiet this long and the server sends a PING...
const PING_AFTER: Duration = Duration::from_secs(120);
/// ...and this long without an answer, it hangs up.
const TIMEOUT_AFTER: Duration = Duration::from_secs(240);
/// Events queued for a client that isn't reading before it's cut off ("SendQ exceeded"). The queue
/// has its own bound in bytes too (see [`crate::outbox`]), which cuts it off the same way.
const MAX_SENDQ: usize = 4096;
const MAX_SASL_FAILURES: u32 = 3;
/// How much a message may grow as its links become names, whatever its emoji grew by. It's split into
/// lines, so it may be longer than one that's sent, and this is more than the [`text::MAX_LINES`]
/// that are shown. It keeps one that's nothing but links from growing without end.
const MAX_READABLE: usize = 4 * MAX_TEXT_LEN;
/// Flood control: lines a client may send at once, and how fast that allowance comes back.
/// Past it, its lines are held back ("fake lag") rather than dropped.
const FLOOD_BURST: f64 = 20.0;
const FLOOD_PER_SEC: f64 = 2.0;
/// What a PRIVMSG or NOTICE costs from that allowance: about one chat message a second.
const MESSAGE_COST: f64 = 2.0;
/// Most messages one CHATHISTORY request returns (`CHATHISTORY=` in ISUPPORT).
const CHATHISTORY_MAX: usize = 100;
/// Positions before and after every message.
const START: Pos = (i64::MIN, i64::MIN);
const END: Pos = (i64::MAX, i64::MAX);
const CAPS: &[&str] = &[
    "account-tag",
    "away-notify",
    "batch",
    "cap-notify",
    "draft/chathistory",
    "draft/message-edit",
    "draft/read-marker",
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
/// Longest nickname, and longest channel name with its `#`, advertised in ISUPPORT.
const NICKLEN: usize = 64;
const CHANNELLEN: usize = 64;
/// No typing in a conversation for this long and the connection counts as idle, like an app
/// with no input (see [`ClientMsg::SetIdle`]).
const IDLE_AFTER: Duration = Duration::from_secs(IDLE_AFTER_SECS);

/// What IRC shows of a person besides their nickname: admin, their Fireside nickname, and their
/// away message.
type PersonState = (bool, String, Option<&'static str>);

/// The away message IRC shows for someone: Fireside's Away and Do Not Disturb are IRC away, and
/// so is someone whose devices have all gone idle.
fn away_reason(user: &UserInfo) -> Option<&'static str> {
    match user.shown_presence() {
        Presence::Away if user.presence == Presence::Online => Some("Idle"),
        Presence::Away => Some("Away"),
        Presence::DoNotDisturb => Some("Do Not Disturb"),
        Presence::Online | Presence::Invisible => None,
    }
}

/// An IRC away message that asks for Do Not Disturb rather than plain Away. It's also what
/// [`away_reason`] sends, so a client echoing it back keeps the status.
fn asks_for_dnd(reason: &str) -> bool {
    let reason = reason.trim().trim_end_matches(['.', '!']);
    reason.eq_ignore_ascii_case("dnd") || reason.eq_ignore_ascii_case("do not disturb")
}

/// The message a msgid names: `<id>`, or `<id>-<n>` for a later line of a long one.
fn message_id(msgid: &str) -> Option<MessageId> {
    msgid.split('-').next()?.parse().ok()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Continue,
    Quit,
}

/// A reaction this connection asked for. Its echo only shows to clients with `echo-message`;
/// the same reaction made on another of the identity's devices always shows.
struct OwnReaction {
    channel: ChannelId,
    message: MessageId,
    /// Its storage key ([`crate::reactions::key`]), the same however the emoji was spelled.
    key: String,
    added: bool,
    /// How many events will have been read by the time its echo has, if the server sends one
    /// (not for a reaction already there, or one it refuses). `None` while the request is being
    /// handled; see [`Irc::queued`].
    until: Option<u64>,
}

pub async fn run<S>(stream: S, peer: SocketAddr, secure: bool, ctx: Arc<Ctx>) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    let mut irc = Irc::new(ctx, peer, secure, LineReader::new(reader), writer);
    let result = irc.run().await;
    if result.as_ref().is_err_and(crate::db::failed) {
        irc.fatal("The server's database had a problem");
    }
    // Whatever is still queued, usually the ERROR that explains why.
    let _ = irc.flush().await;
    if irc.leave() {
        // So the member list's last seen (and pruning) counts from when they left.
        if let Err(e) = irc.ctx.db.touch_user(&irc.uid).await {
            tracing::warn!(uid = %irc.uid, "couldn't record when they left: {e:#}");
        }
    }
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
    /// Ids of messages this connection sent or edited, until their live copy comes back. Those
    /// are only shown to clients with `echo-message`; our identity's messages from other devices
    /// always are.
    own_sent: HashSet<i64>,
    /// Reactions this connection asked for, until their echo comes back or can no longer come.
    own_reactions: Vec<OwnReaction>,
    /// Events read from the queue so far, to tell when an [`OwnReaction`]'s echo is overdue.
    events: u64,
    /// Ids of messages shown as more than one line, whose edits a single EDIT can't replace.
    long_messages: HashSet<i64>,
    /// The latest read marker shown per target. Another connection's notice can arrive after a
    /// newer one, and a marker must never be shown moving back.
    markers: HashMap<Target, i64>,
    /// The role list as of the last [`ServerMsg::RolesUpdated`], to tell who's an op (`@`).
    roles: Arc<Vec<Role>>,
    channels: Vec<Channel>,
    chan_names: HashMap<ChannelId, String>,
    /// Text channels this connection has left. Everyone is in every channel otherwise.
    parted: HashSet<ChannelId>,
    next_batch: u32,
    /// The ids of the messages replayed per channel. Live copies of those still in the queue are
    /// skipped, so nothing shows twice. Not just the first and last: one a moderator approves later
    /// can belong between them.
    replayed: HashMap<ChannelId, HashSet<i64>>,
    /// What this identity's other IRC connections tell this one.
    notes: Option<mpsc::UnboundedReceiver<Note>>,

    tokens: f64,
    refilled: Instant,
    last_heard: Instant,
    pinged: bool,
    /// When the person last did something themselves (spoke, joined, read), rather than their
    /// client doing it for them.
    last_active: Instant,
    /// Whether the hub has been told this connection is idle.
    idle: bool,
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
            roles: Arc::default(),
            nicks: HashMap::new(),
            own_sent: HashSet::new(),
            own_reactions: Vec::new(),
            events: 0,
            long_messages: HashSet::new(),
            markers: HashMap::new(),
            channels: Vec::new(),
            chan_names: HashMap::new(),
            parted: HashSet::new(),
            next_batch: 0,
            replayed: HashMap::new(),
            notes: None,
            tokens: FLOOD_BURST,
            refilled: Instant::now(),
            last_heard: Instant::now(),
            pinged: false,
            last_active: Instant::now(),
            idle: false,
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

    /// Takes this connection out of the hub, if it got in. True if it did.
    fn leave(&mut self) -> bool {
        self.client = None;
        self.ctx.irc.remove(self.session);
        if self.session == 0 {
            return false;
        }
        // The hub tells whoever could see us, unless a kick or ban already took us out.
        self.ctx.hub.remove(self.session);
        tracing::info!(peer = %self.peer, uid = %self.uid, session = self.session, "IRC user disconnected");
        true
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

    /// [`Self::reply`] with `items` as its text, separated by spaces, over as many lines as it takes.
    fn reply_list(&mut self, code: &str, args: &[&str], items: Vec<String>) {
        let mut chunk = String::new();
        for item in items {
            if !chunk.is_empty() && chunk.len() + item.len() > 380 {
                self.reply(code, args, &std::mem::take(&mut chunk));
            }
            if !chunk.is_empty() {
                chunk.push(' ');
            }
            chunk.push_str(&item);
        }
        if !chunk.is_empty() {
            self.reply(code, args, &chunk);
        }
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

    fn person_state(&self, uid: &str) -> Option<PersonState> {
        self.person(uid).map(|u| (self.is_op(u), u.nickname.clone(), away_reason(u)))
    }

    /// Whether to leave someone out altogether: anyone else who's invisible, even in a voice
    /// channel, since IRC has no voice to show them in. The hub already leaves out the rest of
    /// their sessions.
    fn hidden(&self, user: &UserInfo) -> bool {
        user.uid != self.uid && user.presence == Presence::Invisible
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
            let line = Line::new("", "PING").text(&self.server);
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
        let line = Line::new(&self.server, "PONG").arg(&self.server).text(msg.param(0).unwrap_or(""));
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
    async fn admit(&mut self, uid: String) -> anyhow::Result<Option<(Receiver, ServerInfo)>> {
        let ctx = self.ctx.clone();
        let Some(known) = ctx.db.known_user(&uid).await? else {
            self.fatal("Unknown identity");
            return Ok(None);
        };
        if let Some(reason) = ctx.db.ban_reason(&uid).await? {
            self.refuse_banned(&reason);
            return Ok(None);
        }
        // IRC can't prove a level, so it goes by the one they last had in the Fireside app.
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

        // Held until the session is registered, so a role change can't land between reading their
        // roles and the hub knowing about them.
        let role_guard = ctx.role_lock.lock().await;
        // Nor can a ban, which holds it too: one that landed since the check above is seen here,
        // and a later one finds the session registered and ends it.
        if let Some(reason) = ctx.db.ban_reason(&uid).await? {
            self.refuse_banned(&reason);
            return Ok(None);
        }
        if let Some(sign_in) = ctx.sign_in_needed(&uid).await? {
            self.fatal(&format!("Sign in with {} in the Fireside app first", sign_in.name()));
            return Ok(None);
        }
        let roles = ctx.db.member_roles(&uid).await?;
        let first_seen = ctx.db.member(&uid).await?.map_or_else(crate::db::now, |m| m.first_seen);
        let presence = ctx.db.presence(&uid).await?;
        let session = ctx.hub.next_session_id();
        let me = UserInfo {
            session,
            uid: uid.clone(),
            nickname: known.nickname.clone(),
            avatar: known.avatar,
            roles,
            first_seen,
            voice_channel: None,
            voice: VoiceState::default(),
            security_level: level,
            profile: known.profile,
            public_key: ctx.db.user_public_key(&uid).await?.unwrap_or_default(),
            presence,
            idle: false,
            entry_sound: None,
        };
        let (tx, rx) = outbox::channel();
        let max_clients = ctx.config().max_clients;
        // Announces the session to everyone too.
        let registered = ctx.hub.register(me.clone(), tx.clone(), None, max_clients);
        // Under the lock timeouts change under, so a newer one can't be overtaken by this.
        if let Some(timeout) = ctx.timeouts.own(&uid, crate::db::now()) {
            let _ = tx.send(ServerMsg::TimedOut(Some(timeout)));
        }
        drop(role_guard);
        let Ok(users) = registered else {
            self.fatal("This server is full");
            return Ok(None);
        };
        self.session = session;
        self.uid = uid.clone();
        self.notes = Some(ctx.irc.add(session, &uid));
        // Our view starts from the registration snapshot. Anything that changed since is already
        // queued and is applied on top, so nothing is lost or applied twice.
        self.users = users.into_iter().filter(|u| !self.hidden(u)).map(|u| (u.session, u)).collect();
        self.roles = ctx.roles();
        self.nicks = self.assign_nicks();
        // The channels this identity can see. Changes since registering are queued as events.
        let channels = ctx.hub.user(session).map(|u| ctx.visible_channels(&u)).unwrap_or_default();
        self.chan_names = names::channel_names(&channels);
        self.channels = channels;
        let server = ctx.config().server_info();
        ctx.db.touch_user(&uid).await?;
        self.client = Some(Client::new(session, uid.clone(), tx, ctx.clone()));
        tracing::info!(peer = %self.peer, %uid, session, "{} connected over IRC", known.nickname);
        Ok(Some((rx, server)))
    }

    fn refuse_banned(&mut self, reason: &str) {
        self.reply("465", &[], &bans::with_reason("You are banned from this server", reason));
        self.fatal(&bans::with_reason("Banned", reason));
    }

    // ---- Signed in ----

    async fn serve(&mut self, rx: &mut Receiver) -> anyhow::Result<()> {
        let mut tick = tokio::time::interval(Duration::from_secs(15));
        let mut notes = self.notes.take().unwrap_or_else(|| mpsc::unbounded_channel().1);
        loop {
            // A client that stops reading blocks this write; meanwhile the queue keeps filling, so
            // it's watched here too.
            let sendq_exceeded = tokio::select! {
                written = self.flush() => {
                    written?;
                    false
                }
                () = async {
                    while rx.len() <= MAX_SENDQ && !rx.has_overflowed() {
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
                        let flow = self.command(&raw).await?;
                        self.queued(rx.len());
                        flow
                    }
                },
                msg = rx.recv() => match msg {
                    None => Flow::Quit,
                    Some(_) if rx.len() > MAX_SENDQ || rx.has_overflowed() => {
                        self.fatal("SendQ exceeded");
                        Flow::Quit
                    }
                    Some(msg) => self.event(msg).await?,
                },
                Some(note) = notes.recv() => {
                    self.note(note);
                    Flow::Continue
                }
                _ = tick.tick() => {
                    self.idle_check().await?;
                    self.keepalive()
                }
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

    /// Ops (`@`) are the people with the Administrator permission.
    fn is_op(&self, user: &UserInfo) -> bool {
        user.permissions(&self.roles).has(Permissions::ADMINISTRATOR)
    }

    /// True if I hold `perm`. The server checks again; this just answers in IRC's terms.
    fn can(&self, perm: Permissions) -> bool {
        self.my_info().is_some_and(|u| u.permissions(&self.ctx.roles()).has(perm))
    }

    /// Who a message from IRC pings, and its body as Fireside should see it. People are named by
    /// their IRC nickname (`nick:` or `@nick`), which is unique, or by a Fireside nickname nobody
    /// else online shares; an IRC nickname is swapped for the Fireside one, which is what the app
    /// shows and the server checks. Roles are named as `@Role`. Where names overlap the longest
    /// wins. The server drops any ping the sender may not make.
    fn pings(&self, body: &str) -> (String, Vec<String>, Vec<fireside_proto::RoleId>) {
        let people = self.people();
        let shared =
            |u: &UserInfo| people.iter().any(|o| o.uid != u.uid && mention::same_name(&o.nickname, &u.nickname));
        // (name to match, whose uid and Fireside nickname); roles have no uid.
        let mut names: Vec<(&str, Option<&UserInfo>)> = Vec::new();
        for u in &people {
            if let Some(nick) = self.nicks.get(&u.uid) {
                names.push((nick.as_str(), Some(*u)));
            }
            if !shared(u) {
                names.push((u.nickname.as_str(), Some(*u)));
            }
        }
        // Only roles the sender may ping, so one they can't doesn't outmatch a person's name.
        let everyone = self.can(Permissions::MENTION_EVERYONE);
        let roles: Vec<&Role> = self.roles.iter().filter(|r| !r.is_everyone() && (r.mentionable || everyone)).collect();
        names.extend(roles.iter().map(|r| (r.name.as_str(), None)));
        let list: Vec<&str> = names.iter().map(|(n, _)| *n).collect();

        let (mut text, mut last) = (String::with_capacity(body.len()), 0);
        let (mut uids, mut role_ids): (Vec<String>, Vec<fireside_proto::RoleId>) = (Vec::new(), Vec::new());
        for found in mention::find(body, &list) {
            let at = body[found.range.start..].starts_with('@');
            match names[found.who].1 {
                Some(u) => {
                    let name_at = found.range.start + usize::from(at);
                    text.push_str(&body[last..name_at]);
                    text.push_str(&u.nickname);
                    last = found.range.end;
                    if u.uid != self.uid && !uids.contains(&u.uid) {
                        uids.push(u.uid.clone());
                    }
                }
                None if at => {
                    let id = roles[found.who - (names.len() - roles.len())].id;
                    if !role_ids.contains(&id) {
                        role_ids.push(id);
                    }
                }
                None => {}
            }
        }
        text.push_str(&body[last..]);
        // A nickname like `Ash @everyone` mustn't turn a plain `Ash_everyone:` into a mass ping
        // (or an `@here` into an `@everyone`): then the text goes as typed, and the server drops
        // the pings it no longer names.
        let mass = |t: &str| mention::find_mass(t).into_iter().map(|(_, m)| m).collect::<Vec<_>>();
        if mass(&text) != mass(body) {
            return (body.to_owned(), uids, role_ids);
        }
        (text, uids, role_ids)
    }

    /// Tells joined channels that the person signed in as `uid` gained or lost op.
    fn op_changed(&mut self, uid: &str, op: bool) {
        let nick = self.nick_of(uid);
        let change = if op { "+o" } else { "-o" };
        for (_, chan) in self.joined() {
            let line = Line::new(&self.server, "MODE").arg(&chan).arg(change).arg(&nick).done();
            self.push(line);
        }
    }

    fn channel(&self, id: ChannelId) -> Option<&Channel> {
        self.channels.iter().find(|c| c.id == id)
    }

    fn channel_by_name(&self, name: &str) -> Option<ChannelId> {
        let name = fold(name);
        self.chan_names.iter().find(|(_, n)| fold(n) == name).map(|(id, _)| *id)
    }

    /// May this session see `id` right now? `chan_names` can lag a queued channel list, so
    /// anything read straight from the database checks this too.
    fn sees(&self, id: ChannelId) -> bool {
        self.ctx.hub.user(self.session).is_some_and(|u| self.ctx.can_view(&u, id))
    }

    /// How a link to channel `id` reads here: `#name` as IRC knows it, or just the name of a voice
    /// channel, which IRC doesn't have. No `#` there, which clients would make a link to nowhere.
    fn channel_link(&self, id: ChannelId) -> String {
        match (self.chan_names.get(&id), self.channel(id)) {
            (Some(name), _) if self.sees(id) => name.clone(),
            (None, Some(channel)) if self.sees(id) => format!("{} (voice)", channel.name),
            _ => channel_link::UNKNOWN.to_owned(),
        }
    }

    /// `body` with a link for each `#name` that IRC knows a channel by. The server links the names
    /// the app shows. One that was just hidden stays as typed, like any name that's no channel's.
    fn link_channels(&self, body: &str) -> String {
        let seen = self.chan_names.iter().filter(|(id, _)| self.sees(**id));
        channel_link::tag(body, seen.filter_map(|(id, name)| Some((name.strip_prefix('#')?, *id))))
    }

    /// `body`, stored text, with the server's emoji as `:name:`, by the name they have now, and
    /// links to channels as [`Self::channel_link`] says.
    fn readable(&self, body: &str) -> String {
        let body = fireside_proto::emoji::untag(body, &self.ctx.config().custom_emoji());
        channel_link::untag(&body, |id| self.channel_link(id), body.len() + MAX_READABLE)
    }

    /// The UID of whoever has this IRC nickname.
    fn uid_by_nick(&self, nick: &str) -> Option<String> {
        let nick = fold(nick);
        self.nicks.iter().find(|(_, n)| fold(n) == nick).map(|(uid, _)| uid.clone())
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
        let cost = if matches!(msg.command.as_str(), "PRIVMSG" | "NOTICE" | "EDIT") { MESSAGE_COST } else { 1.0 };
        self.throttle(cost).await;
        // Kicked or banned: nothing they sent counts any more, and why is next in the queue.
        if self.ctx.hub.user(self.session).is_none() {
            return Ok(Flow::Continue);
        }
        // What the person does themselves. Clients send NOTICE, AWAY and the rest on their own.
        if matches!(
            msg.command.as_str(),
            "PRIVMSG" | "JOIN" | "PART" | "TOPIC" | "NICK" | "SETNAME" | "KICK" | "TIMEOUT" | "MARKREAD" | "EDIT"
        ) {
            self.active().await?;
        }
        let Some(command) = Command::of(&msg) else {
            self.reply("421", &[&msg.command], "Unknown command");
            return Ok(Flow::Continue);
        };
        if command.takes_part(&msg)
            && let Some(why) = self.ctx.timeouts.refusal(&self.uid)
        {
            self.timed_out(command, &msg, &why);
            return Ok(Flow::Continue);
        }
        match command {
            Command::Ping => self.pong(&msg),
            Command::Pong => {}
            Command::Tagmsg => self.tagmsg(&msg).await?,
            Command::Quit => {
                self.fatal("Quit");
                return Ok(Flow::Quit);
            }
            Command::Cap => self.cap(&msg),
            Command::Privmsg => self.privmsg(&msg, false).await?,
            Command::Notice => self.privmsg(&msg, true).await?,
            Command::Edit => self.edit(&msg).await?,
            Command::Join => self.join(&msg).await?,
            Command::Part => self.part(&msg),
            Command::Names => self.names_cmd(&msg),
            Command::Topic => self.topic(&msg).await?,
            Command::List => self.list(),
            Command::Who => self.who(&msg),
            Command::Whois => self.whois(&msg),
            Command::Mode => self.mode(&msg).await?,
            Command::Kick => self.kick(&msg).await?,
            Command::Timeout => self.timeout(&msg).await?,
            Command::Nick => self.nick(&msg).await?,
            Command::Setname => self.setname(&msg).await?,
            Command::Chathistory => self.chathistory(&msg).await,
            Command::Markread => self.markread(&msg).await,
            Command::Away => self.away(&msg).await?,
            Command::Motd => self.motd(),
            Command::Lusers => self.lusers(),
            Command::Ison => {
                let wanted = msg.params.join(" ");
                let present: Vec<String> = wanted
                    .split_whitespace()
                    .filter_map(|n| self.uid_by_nick(n).and_then(|uid| self.nicks.get(&uid).cloned()))
                    .collect();
                self.reply("303", &[], &present.join(" "));
            }
            Command::Userhost => {
                let found: Vec<String> = msg
                    .params
                    .iter()
                    .take(5)
                    .filter_map(|n| self.uid_by_nick(n))
                    .map(|uid| {
                        let away = if self.person(&uid).and_then(away_reason).is_some() { '-' } else { '+' };
                        format!("{}={away}{IDENT}@{uid}", self.nicks[&uid])
                    })
                    .collect();
                self.reply("302", &[], &found.join(" "));
            }
            Command::Version => {
                let server = self.server.clone();
                self.reply("351", &[VERSION, &server], "Fireside IRC gateway");
            }
            Command::Register => self.reply("462", &[], "You may not reregister"),
            Command::Authenticate => self.reply("907", &[], "You have already authenticated"),
        }
        Ok(Flow::Continue)
    }

    /// Tells someone who's timed out that `command` isn't for now, where their client shows it.
    fn timed_out(&mut self, command: Command, msg: &Message, why: &str) {
        let target = msg.param(0).unwrap_or("*").to_owned();
        match command {
            Command::Privmsg => self.reply("404", &[&target], why),
            Command::Topic | Command::Mode | Command::Kick => self.reply("482", &[&target], why),
            Command::Edit => {
                let id = msg.tags.iter().find(|(k, _)| k == "draft/target-msgid").map_or("*", |(_, v)| v).to_owned();
                self.fail("EDIT", "EDIT_FORBIDDEN", &[&target, &id], why)
            }
            _ => self.notice(why),
        }
    }

    /// `AWAY :message` sets Fireside's Away (or Do Not Disturb, for a message asking for it), and
    /// `AWAY` alone sets Online, on every device. Fireside keeps no away message of its own.
    /// Two exceptions, because IRC clients often mark themselves away on their own: a plain
    /// away message leaves Do Not Disturb as it is, and nothing here lifts Invisible, which IRC
    /// can't show (that's changed in the app).
    async fn away(&mut self, msg: &Message) -> anyhow::Result<()> {
        let reason = msg.param(0).map(str::trim).filter(|m| !m.is_empty());
        if reason.is_none() {
            // Back: not idle either.
            self.active().await?;
        }
        // Decided against the stored status, not this connection's view of it, which may not
        // have heard of a change made on another device yet.
        let choose = |current| match reason {
            _ if current == Presence::Invisible => current,
            Some(r) if asks_for_dnd(r) => Presence::DoNotDisturb,
            Some(_) if current == Presence::DoNotDisturb => current,
            Some(_) => Presence::Away,
            None => Presence::Online,
        };
        let current = match &self.client {
            Some(client) => client.set_presence_with(choose).await?,
            None => Presence::Online,
        };
        if reason.is_some() {
            self.reply("306", &[], "You have been marked as being away");
        } else {
            self.reply("305", &[], "You are no longer marked as being away");
        }
        if current == Presence::Invisible {
            self.notice("You're invisible in Fireside, so nobody sees you as away or here. Change it in the app.");
        }
        Ok(())
    }

    /// The person did something: this connection isn't idle.
    async fn active(&mut self) -> anyhow::Result<()> {
        self.last_active = Instant::now();
        if self.idle {
            self.idle = false;
            self.fireside(ClientMsg::SetIdle { idle: false }).await?;
        }
        Ok(())
    }

    /// Marks the connection idle once the person has done nothing for [`IDLE_AFTER`].
    async fn idle_check(&mut self) -> anyhow::Result<()> {
        if !self.idle && self.last_active.elapsed() >= IDLE_AFTER {
            self.idle = true;
            self.fireside(ClientMsg::SetIdle { idle: true }).await?;
        }
        Ok(())
    }

    // ---- Fireside events ----

    async fn event(&mut self, msg: ServerMsg) -> anyhow::Result<Flow> {
        self.events += 1;
        match msg {
            // Someone's other devices come and go without a JOIN or QUIT: IRC sees the person.
            // Someone going invisible looks like them leaving.
            ServerMsg::UserJoined(user) | ServerMsg::UserUpdated(user) if self.hidden(&user) => {
                self.user_left(user.session)
            }
            ServerMsg::UserJoined(user) | ServerMsg::UserUpdated(user) => {
                let (uid, before) = (user.uid.clone(), self.person_state(&user.uid));
                self.users.insert(user.session, user);
                self.refresh_nicks();
                self.person_changed(&uid, before);
            }
            ServerMsg::UserLeft { session } => self.user_left(session),
            ServerMsg::Text(message) => self.live_text(&message).await?,
            ServerMsg::MessageEdited(message) => self.edited(&message),
            ServerMsg::Reacted { channel, message, emoji, uid, added } => {
                self.reacted(channel, message, &emoji, &uid, added)
            }
            ServerMsg::RolesUpdated(roles) => {
                let roles = Arc::new(roles);
                let admin = |u: &UserInfo, roles: &[Role]| u.permissions(roles).has(Permissions::ADMINISTRATOR);
                let changed: Vec<(String, bool)> = self
                    .people()
                    .into_iter()
                    .filter(|u| admin(u, &self.roles) != admin(u, &roles))
                    .map(|u| (u.uid.clone(), admin(u, &roles)))
                    .collect();
                self.roles = roles;
                for (uid, op) in changed {
                    self.op_changed(&uid, op);
                }
            }
            ServerMsg::ChannelsUpdated(channels) => self.channels_updated(channels).await?,
            ServerMsg::Kicked { reason, banned } => {
                self.fatal(&bans::with_reason(if banned { "Banned" } else { "Kicked" }, &reason));
                return Ok(Flow::Quit);
            }
            ServerMsg::Error { message } => self.notice(&message),
            // Moderators decide in the app. Whoever sent it from here hears what became of it.
            ServerMsg::MessageHeld(held) => {
                if self.own_sent.contains(&held.message.id) {
                    self.held_notice(held.message.channel, "is waiting for a moderator to approve it");
                }
            }
            ServerMsg::HeldReviewed(review) => {
                let mine = self.own_sent.contains(&review.message);
                if review.outcome != HeldOutcome::Approved {
                    self.own_sent.remove(&review.message);
                }
                match review.outcome {
                    HeldOutcome::Approved if mine => self.held_notice(review.channel, "was approved"),
                    HeldOutcome::Declined if mine => self.held_notice(review.channel, "was declined by a moderator"),
                    _ => {}
                }
            }
            ServerMsg::TimedOut(Some(timeout)) => self.notice(&timeouts::notice(&timeout)),
            ServerMsg::TimedOut(None) => self.notice(timeouts::OVER),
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
            | ServerMsg::SoundPlayed { .. }
            | ServerMsg::SoundClip { .. }
            | ServerMsg::ServerUpdated(_)
            | ServerMsg::CategoriesUpdated(_)
            | ServerMsg::KnownUser(_)
            | ServerMsg::UserUnknown { .. }
            | ServerMsg::GifSearch(_)
            | ServerMsg::VideoStreams(_)
            | ServerMsg::VideoAccepted { .. }
            | ServerMsg::VideoStopped { .. }
            | ServerMsg::KeyframeRequested { .. }
            | ServerMsg::VideoLimits(_)
            // Direct messages are end-to-end encrypted, so only the app can read them. They stay
            // queued until it connects.
            | ServerMsg::DirectMessages(_)
            | ServerMsg::DmStored { .. }
            | ServerMsg::DmRejected { .. }
            // Typing notices only show in the app.
            | ServerMsg::Typing { .. }
            // IRC sessions are never in voice.
            | ServerMsg::VoiceMovedElsewhere { .. }
            // Member lists, pruning and message deletion only show in the app.
            | ServerMsg::Members(_)
            | ServerMsg::MemberUpdated(_)
            | ServerMsg::PruneResult { .. }
            | ServerMsg::MembersRemoved { .. }
            | ServerMsg::MessageDeleted { .. }
            | ServerMsg::ScheduledTexts(_)
            // IRC has no pins; the app shows them.
            | ServerMsg::Pins { .. }
            | ServerMsg::PinChanged(_)
            // Owning the server gives nothing over IRC, which can't edit roles.
            | ServerMsg::ServerOwner { .. }
            // The ban list is asked for with MODE.
            | ServerMsg::Bans { .. }
            | ServerMsg::BanAdded(_)
            | ServerMsg::BanLifted { .. }
            // Only the app shows the audit log.
            | ServerMsg::AuditLog { .. }
            | ServerMsg::AuditLogged(_)
            // So are held messages, and AutoMod's words.
            | ServerMsg::HeldMessages(_)
            | ServerMsg::AutomodWords(_)
            | ServerMsg::RoleUpdateDone { .. }
            // The app lists these.
            | ServerMsg::Timeouts { .. }
            | ServerMsg::TimeoutSet(_)
            | ServerMsg::TimeoutEnded { .. }
            // Browsers only.
            | ServerMsg::Challenge { .. }
            // IRC pages history with CHATHISTORY instead.
            | ServerMsg::HistoryBefore { .. }
            | ServerMsg::HistoryAround { .. }
            // Only the app searches.
            | ServerMsg::SearchResults { .. }
            | ServerMsg::SearchFailed { .. }
            // Files are sent and fetched by the app; here they're only named.
            | ServerMsg::UploadProgress { .. }
            | ServerMsg::UploadRefused { .. }
            | ServerMsg::AttachmentChunk { .. }
            | ServerMsg::AttachmentUnavailable { .. }
            // IRC has MARKREAD instead, and no list of mentions.
            | ServerMsg::ReadState(_)
            | ServerMsg::Mentions { .. }
            // Webhooks and apps are set up in the app, and it runs their commands.
            | ServerMsg::Available(_)
            | ServerMsg::Integrations(_)
            | ServerMsg::IntegrationDone { .. }
            | ServerMsg::CommandDone { .. }
            // Only the app's Server settings asks for this.
            | ServerMsg::ServerUpdate(_)
            // Signing in takes the app.
            | ServerMsg::SignIn(_)
            | ServerMsg::SignInStarted { .. }
            | ServerMsg::SignInFailed { .. }
            | ServerMsg::IdentityFound { .. }
            | ServerMsg::BackupRefused { .. }
            | ServerMsg::SignedOut { .. } => {}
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
            format!("CHANNELLEN={CHANNELLEN}"),
            "CHANTYPES=#".to_owned(),
            format!("CHATHISTORY={CHATHISTORY_MAX}"),
            // The only client-only tags passed on: replies and reactions. The rest (`+typing`,
            // say) are dropped, so clients needn't send them.
            "CLIENTTAGDENY=*,-draft/react,-draft/reply,-draft/unreact".to_owned(),
            "MODES=4".to_owned(),
            "MSGREFTYPES=timestamp,msgid".to_owned(),
            format!("NETWORK={network}"),
            format!("NICKLEN={NICKLEN}"),
            "PREFIX=(o)@".to_owned(),
            "TARGMAX=JOIN:,KICK:1,NAMES:1,NOTICE:4,PART:,PRIVMSG:4,WHOIS:1".to_owned(),
            format!("TOPICLEN={}", fireside_proto::MAX_TOPIC_CHARS),
            "UTF8ONLY".to_owned(),
        ];
        // At most 15 parameters a line, with the nickname and the text.
        for chunk in tokens.chunks(12) {
            let chunk: Vec<&str> = chunk.iter().map(String::as_str).collect();
            self.reply("005", &chunk, "are supported by this server");
        }
        self.lusers();
        self.motd();
        self.notice(
            "This is a Fireside server. Its text channels are all here; voice channels and their chats, images \
             and direct messages need the Fireside app.",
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

    /// A session went away (or out of sight). QUIT once the last of that person's sessions has.
    fn user_left(&mut self, session: SessionId) {
        let Some(user) = self.users.remove(&session) else { return };
        let gone = self.person(&user.uid).is_none();
        if gone {
            let nick = self.nicks.remove(&user.uid).unwrap_or_else(|| names::sanitize_nick(&user.nickname));
            if !self.joined().is_empty() {
                let line = Line::new(&Self::hostmask(&nick, &user.uid), "QUIT").text("Left the server");
                self.push(line);
            }
        }
        let before = (!gone).then(|| (self.is_op(&user), user.nickname.clone(), away_reason(&user)));
        self.refresh_nicks();
        self.person_changed(&user.uid, before);
    }

    /// Announces a change to someone already here: MODE when they became or stopped being an
    /// admin, SETNAME when their Fireside nickname changed, AWAY (`away-notify`) when they went
    /// away or came back. `before` is what [`Self::person_state`] said before the change.
    fn person_changed(&mut self, uid: &str, before: Option<PersonState>) {
        let (Some((was_admin, old_name, was_away)), Some((admin, name, away))) = (before, self.person_state(uid))
        else {
            return;
        };
        if was_admin != admin {
            self.op_changed(uid, admin);
        }
        if old_name != name && self.has("setname") {
            let line = Line::new(&self.mask_of(uid), "SETNAME").text(&name);
            self.push(line);
        }
        if was_away != away {
            self.away_notify(uid, away);
        }
    }

    /// `away-notify`: someone else sharing a channel with us went away (`Some`) or came back.
    fn away_notify(&mut self, uid: &str, away: Option<&str>) {
        if uid == self.uid || !self.has("away-notify") || self.joined().is_empty() {
            return;
        }
        let line = Line::new(&self.mask_of(uid), "AWAY");
        let line = match away {
            Some(reason) => line.text(reason),
            None => line.done(),
        };
        self.push(line);
    }

    /// Recomputes everyone's IRC nickname and announces what changed: NICK for renames, JOIN for
    /// people who arrived. A nickname is always given up before someone else takes it, since no two
    /// people can have the same one on IRC.
    fn refresh_nicks(&mut self) {
        let new = self.assign_nicks();
        let old = std::mem::replace(&mut self.nicks, new);
        let joined = self.joined();
        let uids: Vec<String> = self.people().iter().map(|u| u.uid.clone()).collect();
        // (uid, the nickname the client knows, the new one)
        let mut renames: Vec<(String, String, String)> = uids
            .iter()
            .filter(|uid| **uid == self.uid || !joined.is_empty())
            .filter_map(|uid| Some((uid.clone(), old.get(uid)?.clone(), self.nicks[uid].clone())))
            .filter(|(_, before, nick)| before != nick)
            .collect();
        while !renames.is_empty() {
            let free = renames.iter().position(|(uid, _, nick)| {
                !renames.iter().any(|(other, held, _)| other != uid && fold(held) == fold(nick))
            });
            let (uid, before, nick) = match free {
                Some(i) => renames.remove(i),
                // They're trading nicknames, so one of them steps aside for the others first.
                None => {
                    let (uid, before, _) = &mut renames[0];
                    let mut aside = format!("_{uid}");
                    while old.values().chain(self.nicks.values()).any(|n| fold(n) == fold(&aside)) {
                        aside.push('_');
                    }
                    (uid.clone(), std::mem::replace(before, aside.clone()), aside)
                }
            };
            let line = Line::new(&Self::hostmask(&before, &uid), "NICK").text(&nick);
            self.push(line);
        }
        for uid in uids {
            if uid == self.uid || old.contains_key(&uid) {
                continue;
            }
            let nick = self.nicks[&uid].clone();
            let admin = self.person(&uid).is_some_and(|u| self.is_op(u));
            for (_, chan) in &joined {
                let line = self.join_line(&uid, chan);
                self.push(line);
                if admin {
                    let line = Line::new(&self.server, "MODE").arg(chan).arg("+o").arg(&nick).done();
                    self.push(line);
                }
            }
            // Arriving already away: say so after the JOIN, as away-notify asks.
            if let Some(reason) = self.person(&uid).and_then(away_reason) {
                self.away_notify(&uid, Some(reason));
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
        // draft/read-marker: before the end of NAMES.
        if self.has("draft/read-marker") {
            let marker = self.ctx.db.read_marker(&self.uid, &Target::Channel(id).key()).await?;
            // Checked after reading: access may have gone meanwhile.
            if self.sees(id) {
                self.saw_marker(Target::Channel(id), marker);
                self.push_marker(&name, marker);
            }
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
                if self.is_op(u) { format!("@{who}") } else { who }
            })
            .collect();
        entries.sort_by_key(|e| fold(e.trim_start_matches('@')));
        self.reply_list("353", &["=", &name], entries);
        self.reply("366", &[&name], "End of /NAMES list");
    }

    /// Recent messages for a channel just joined, with their original timestamps. Skipped for
    /// clients without `server-time`, which would show old messages as new ones, and for clients
    /// with `draft/chathistory`, which fetch what they're missing themselves.
    async fn replay(&mut self, id: ChannelId) -> anyhow::Result<()> {
        let n = self.ctx.config().irc.history_on_join;
        if n == 0 || !self.has("server-time") || self.has("draft/chathistory") || !self.sees(id) {
            return Ok(());
        }
        let messages = self.ctx.db.history_between(id, START, END, n, true).await?;
        // Checked again: access may have gone while reading.
        if !self.sees(id) {
            return Ok(());
        }
        if messages.is_empty() {
            return Ok(());
        }
        self.replayed.insert(id, messages.iter().map(|m| m.message.id).collect());
        let chan = self.chan_names.get(&id).cloned().unwrap_or_default();
        let batch = self.open_batch("chathistory", &chan);
        for stored in &messages {
            self.text(&stored.message, stored.ms, batch.as_deref());
        }
        self.close_batch(batch);
        Ok(())
    }

    /// Starts a batch if the client takes them, and returns its reference.
    fn open_batch(&mut self, kind: &str, arg: &str) -> Option<String> {
        if !self.has("batch") {
            return None;
        }
        self.next_batch += 1;
        let batch = format!("h{}", self.next_batch);
        let line = Line::new(&self.server, "BATCH").arg(&format!("+{batch}")).arg(kind);
        let line = if arg.is_empty() { line.done() } else { line.arg(arg).done() };
        self.push(line);
        Some(batch)
    }

    fn close_batch(&mut self, batch: Option<String>) {
        if let Some(batch) = batch {
            let line = Line::new(&self.server, "BATCH").arg(&format!("-{batch}")).done();
            self.push(line);
        }
    }

    /// Someone's IRC nickname from their UID, or a stand-in for people who've left. A webhook or
    /// app says that it's one.
    fn author_nick(&self, uid: &str, nickname: &str) -> String {
        if let Some(nick) = self.nicks.get(uid) {
            return nick.clone();
        }
        let mut base = names::sanitize_nick(nickname);
        if let Some(kind) = author_kind(uid) {
            base = format!("{base}[{}]", kind.noun());
        }
        if self.nicks.values().any(|n| fold(n) == fold(&base)) {
            let short: String = uid.chars().take(4).collect();
            format!("{base}|{short}")
        } else {
            base
        }
    }

    /// A message as it's posted, from the event queue.
    /// Says what became of a message AutoMod held.
    fn held_notice(&mut self, channel: ChannelId, what: &str) {
        let chan = self.chan_names.get(&channel).cloned().unwrap_or_else(|| "a channel".into());
        self.notice(&format!("Your message in {chan} {what}."));
    }

    async fn live_text(&mut self, message: &TextMessage) -> anyhow::Result<()> {
        if !self.chan_names.contains_key(&message.channel) || self.parted.contains(&message.channel) {
            return Ok(());
        }
        // Already shown by the replay on JOIN.
        if self.replayed.get(&message.channel).is_some_and(|ids| ids.contains(&message.id)) {
            return Ok(());
        }
        // Our own messages come back only as an echo, if the client wants one. Messages from our
        // identity's other devices (the app on a phone, say) always show, as from us.
        if self.own_sent.remove(&message.id) && !self.has("echo-message") {
            return Ok(());
        }
        // The same millisecond time CHATHISTORY gives it, so clients can page from it.
        let ms = match self.has("server-time") {
            true => self.ctx.db.message_ms(message.channel, message.id).await?,
            false => None,
        };
        self.text(message, ms.unwrap_or(message.sent_at * 1000), None);
        Ok(())
    }

    /// How much of a line a message's text gets. Cut as if nick and channel were their longest,
    /// so a message is cut the same way live and in history after a rename, and each `<id>-<n>`
    /// msgid always names the same text.
    fn line_budget(&self, message: &TextMessage, chan: &str) -> usize {
        let nick = self.author_nick(&message.author_uid, &message.author_nickname);
        let source = Self::hostmask(&nick, &message.author_uid);
        let longest = Self::hostmask(&"x".repeat(NICKLEN), &message.author_uid).len().max(source.len());
        line::MAX_OUTPUT.saturating_sub(longest + CHANNELLEN.max(chan.len()) + 14)
    }

    /// `body`, `message`'s text, with the names of its files.
    fn with_files(body: String, message: &TextMessage) -> String {
        fireside_proto::attachment::with_stand_in(&body, crate::attachments::names(&message.attachments))
    }

    /// The text of a Fireside message as the PRIVMSG lines it's sent in: at most `most` of them
    /// ([`text::MAX_LINES`] to clients with `message-tags`), the last saying so if there was more.
    ///
    /// IRC has no way to show files, so it names them.
    fn irc_lines(&self, message: &TextMessage, chan: &str, most: usize) -> Vec<String> {
        let budget = self.line_budget(message, chan);
        text::lines(&Self::with_files(self.readable(&message.body), message), budget, most)
    }

    /// A Fireside message as PRIVMSG lines, sent at `ms`, in `batch` if given. Every line gets a
    /// msgid: the message id, then `<id>-<n>` for the second and later lines of a long one. The
    /// line that ends a message cut short is numbered like the rest and has the message's time,
    /// so it's the same line live and in history, and reading up to it reads the message.
    ///
    /// A reply's first line carries `+draft/reply` naming the original. Clients without
    /// `message-tags` can't see that, so they get a `> nick: what they said` line first instead.
    fn text(&mut self, message: &TextMessage, ms: i64, batch: Option<&str>) {
        let Some(chan) = self.chan_names.get(&message.channel).cloned() else { return };
        let nick = self.author_nick(&message.author_uid, &message.author_nickname);
        let source = Self::hostmask(&nick, &message.author_uid);
        let time = text::server_time_ms(ms);
        let tags = self.has("message-tags");
        let mut lines = Vec::new();
        if let Some(reply) = message.reply.as_ref().filter(|_| !tags) {
            // One line however the original was laid out, cut only where it's too long for one.
            let quote = text::to_irc(&self.quote(reply)).join(" ");
            let budget = self.line_budget(message, &chan);
            lines.extend(text::split(&quote, budget).into_iter().map(str::to_owned));
        }
        // A quote's lines count towards the most a message is sent as. Its client sees no msgids,
        // so cutting the text sooner for it changes none.
        let room = text::MAX_LINES.saturating_sub(lines.len());
        lines.extend(self.irc_lines(message, &chan, room));
        for (n, chunk) in lines.iter().enumerate() {
            let mut line = Line::new(&source, "PRIVMSG");
            if self.has("server-time") {
                line = line.tag("time", &time);
            }
            if tags {
                let msgid = if n == 0 { message.id.to_string() } else { format!("{}-{n}", message.id) };
                line = line.tag("msgid", &msgid);
                if n == 0
                    && let Some(reply) = &message.reply
                {
                    line = line.tag("+draft/reply", &reply.to.to_string());
                }
            }
            // A webhook or app has no account.
            if self.has("account-tag") && author_kind(&message.author_uid).is_none() {
                line = line.tag("account", &message.author_uid);
            }
            if let Some(batch) = batch {
                line = line.tag("batch", batch);
            }
            let line = line.arg(&chan).text(chunk);
            self.push(line);
        }
        if lines.len() > 1 {
            self.long_messages.insert(message.id);
        }
    }

    /// A message was edited (draft/message-edit). Clients with the capability get an EDIT if it
    /// was and still is one line; the rest get a NOTICE from the server saying what it says now,
    /// as they'd otherwise never see the change.
    fn edited(&mut self, message: &TextMessage) {
        let Some(chan) = self.chan_names.get(&message.channel).cloned() else { return };
        if self.parted.contains(&message.channel) {
            return;
        }
        if self.own_sent.remove(&message.id) && !self.has("echo-message") {
            return;
        }
        let nick = self.author_nick(&message.author_uid, &message.author_nickname);
        let lines = self.irc_lines(message, &chan, text::MAX_LINES);
        let was_long = self.long_messages.contains(&message.id);
        if lines.len() > 1 {
            self.long_messages.insert(message.id);
        }
        if self.has("draft/message-edit") && self.has("message-tags") && lines.len() == 1 && !was_long {
            let text = &lines[0];
            let mut line = Line::new(&Self::hostmask(&nick, &message.author_uid), "EDIT");
            if self.has("server-time") {
                line = line.tag("time", &text::server_time(message.edited_at.unwrap_or_else(crate::db::now)));
            }
            if self.has("account-tag") {
                line = line.tag("account", &message.author_uid);
            }
            let line =
                line.tag("draft/target-msgid", &message.id.to_string()).tag("draft/edit-text", text).arg(&chan).done();
            self.push(line);
            return;
        }
        let ago = text::ago(crate::db::now() - message.sent_at);
        let notice = format!(
            "{nick} edited a message from {ago}: {}",
            text::to_irc(&Self::with_files(self.readable(&message.body), message)).join(" ")
        );
        let budget = line::MAX_OUTPUT.saturating_sub(self.server.len() + chan.len() + 14);
        for chunk in text::split(&notice, budget) {
            let line = Line::new(&self.server, "NOTICE").arg(&chan).text(chunk);
            self.push(line);
        }
    }

    /// Someone reacted to a message, or took their reaction back: a TAGMSG with `+draft/react`
    /// (or `+draft/unreact`) and `+draft/reply` naming the message, for clients with
    /// `message-tags`. Others get nothing: a NOTICE for every reaction would drown the channel.
    fn reacted(&mut self, channel: ChannelId, message: MessageId, emoji: &str, uid: &str, added: bool) {
        let list = self.ctx.config().custom_emoji();
        // Settled first, so an echo that isn't shown still isn't mistaken for a later one.
        if uid == self.uid && self.own_reaction(channel, message, emoji, added, &list) && !self.has("echo-message") {
            return;
        }
        if !self.has("message-tags") || self.parted.contains(&channel) {
            return;
        }
        let Some(chan) = self.chan_names.get(&channel).cloned() else { return };
        // The server's emoji as `:name:`, by the name they have now, as in message text.
        let emoji = fireside_proto::emoji::untag(emoji, &list);
        let kind = if added { "+draft/react" } else { "+draft/unreact" };
        let source = Self::hostmask(&self.reactor_nick(uid), uid);
        let mut line = Line::new(&source, "TAGMSG").tag(kind, &emoji).tag("+draft/reply", &message.to_string());
        if self.has("server-time") {
            line = line.tag("time", &text::server_time_ms(crate::db::now_ms()));
        }
        if self.has("account-tag") {
            line = line.tag("account", uid);
        }
        let line = line.arg(&chan).done();
        self.push(line);
    }

    /// Someone's IRC nickname, for a reaction. They're almost always here, but an invisible
    /// person isn't, so they get a stand-in as for a message's author.
    fn reactor_nick(&self, uid: &str) -> String {
        if let Some(nick) = self.nicks.get(uid) {
            return nick.clone();
        }
        let nickname = self.ctx.hub.user_by_uid(uid).map_or_else(|| uid.to_owned(), |u| u.nickname);
        self.author_nick(uid, &nickname)
    }

    /// True if one of our identity's reactions is the echo of one this connection asked for,
    /// which it then stops waiting for. Otherwise it came from another device.
    fn own_reaction(
        &mut self,
        channel: ChannelId,
        message: MessageId,
        emoji: &str,
        added: bool,
        list: &[fireside_proto::CustomEmoji],
    ) -> bool {
        let Some((key, _)) = crate::reactions::key(emoji, list, false) else { return false };
        let events = self.events;
        let found = self.own_reactions.iter().position(|r| {
            (r.channel, r.message, r.added) == (channel, message, added)
                && r.key == key
                && r.until.is_none_or(|until| events <= until)
        });
        found.map(|i| self.own_reactions.remove(i)).is_some()
    }

    /// Called after each command with how many events are queued. The server queues a
    /// reaction's echo before it's done with the request, so the echo of any reaction the
    /// command asked for is among those: one that hasn't come by the time they've been read
    /// never will (nothing changed, or the server refused).
    fn queued(&mut self, len: usize) {
        let (events, until) = (self.events, self.events + len as u64);
        self.own_reactions.retain(|r| r.until.is_none_or(|u| events < u));
        for r in &mut self.own_reactions {
            r.until.get_or_insert(until);
        }
    }

    /// What a reply answers, as a quote line for clients that can't see `+draft/reply`.
    fn quote(&self, reply: &Reply) -> String {
        let Some(original) = &reply.original else { return "> (original message deleted)".to_owned() };
        let nick = self.author_nick(&original.author_uid, &original.author_nickname);
        let images = match original.images {
            0 => String::new(),
            1 => "[image]".to_owned(),
            n => format!("[{n} images]"),
        };
        let snippet = self.readable(&original.snippet);
        let said = [snippet.as_str(), images.as_str()].join(" ");
        format!("> {nick}: {}", said.trim())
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
                        let line =
                            Line::new(&me, "PART").arg(old_name).text("This channel was deleted or hidden from you");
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
        let Some(body) = Self::body_from_irc(text) else { return Ok(()) };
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
                    Some(id) => {
                        let (body, pings, role_pings) = self.pings(&self.link_channels(&body));
                        // `+draft/reply=<msgid>`: a later line of a long message stands for it.
                        let reply_to = msg.tag("+draft/reply").and_then(message_id);
                        self.fireside(ClientMsg::SendText {
                            channel: id,
                            body,
                            pings,
                            role_pings,
                            reply_to,
                            attachments: Vec::new(),
                        })
                        .await?
                    }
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

    /// What an IRC line of chat says, as a Fireside message body. `/me waves` becomes `*waves*`;
    /// other CTCP and empty actions aren't chat, so `None`.
    fn body_from_irc(text: &str) -> Option<String> {
        match text::action(text) {
            Some(action) if !action.trim().is_empty() => Some(format!("*{}*", text::from_irc(action).trim())),
            Some(_) => None,
            None if text::is_ctcp(text) => None,
            None => Some(text::from_irc(text)),
        }
    }

    /// `@draft/target-msgid=<msgid>;draft/edit-text=<text> EDIT <#channel>` (draft/message-edit):
    /// edit one of your own messages, from any of your devices. Only a message IRC shows as one
    /// line can be edited here: one line of text can't stand in for several.
    async fn edit(&mut self, msg: &Message) -> anyhow::Result<()> {
        if !self.has("draft/message-edit") {
            self.reply("421", &["EDIT"], "Unknown command");
            return Ok(());
        }
        let target = msg.param(0).unwrap_or("").to_owned();
        let (Some(msgid), Some(new_text)) = (msg.tag("draft/target-msgid"), msg.tag("draft/edit-text")) else {
            self.fail("EDIT", "INVALID_EDIT", &[&target], "Missing draft/target-msgid or draft/edit-text");
            return Ok(());
        };
        let Some(channel) = self.channel_by_name(&target).filter(|_| target.starts_with('#')) else {
            if target.starts_with('#') || self.uid_by_nick(&target).is_none() {
                self.reply("403", &[&target], "No such channel");
            } else {
                self.fail("EDIT", "EDIT_FORBIDDEN", &[&target, msgid], "Direct messages aren't available over IRC");
            }
            return Ok(());
        };
        if self.parted.contains(&channel) {
            self.reply("404", &[&target], "Cannot send to channel (join it first)");
            return Ok(());
        }
        // The second and later lines of a long message are `<id>-<n>`.
        let (id, part) = msgid.split_once('-').unwrap_or((msgid, "0"));
        let message = match (id.parse(), part.parse::<u32>()) {
            (Ok(id), Ok(part)) => self.ctx.db.message(channel, id).await?.map(|m| (m, part)),
            _ => None,
        };
        let Some((message, part)) = message else {
            self.fail("EDIT", "UNKNOWN_MSGID", &[&target, msgid], "This message does not exist");
            return Ok(());
        };
        if message.author_uid != self.uid {
            self.fail("EDIT", "EDIT_FORBIDDEN", &[&target, msgid], "You can only edit your own messages");
            return Ok(());
        }
        let chan = self.chan_names.get(&channel).cloned().unwrap_or(target.clone());
        if part != 0 || self.irc_lines(&message, &chan, text::MAX_LINES).len() > 1 {
            let why = "This message is more than one line on IRC; edit it in the Fireside app";
            self.fail("EDIT", "EDIT_FORBIDDEN", &[&target, msgid], why);
            return Ok(());
        }
        let Some(body) = Self::body_from_irc(new_text).filter(|b| !b.trim().is_empty()) else {
            self.fail("EDIT", "INVALID_EDIT", &[&target, msgid], "Invalid edit text");
            return Ok(());
        };
        // What it linked to and still names, as IRC showed it, then what was typed.
        let body = channel_link::retag(&body, &message.body, |id| self.channel_link(id));
        let (body, pings, role_pings) = self.pings(&self.link_channels(&body));
        self.fireside(ClientMsg::EditMessage { channel, message: message.id, body, pings, role_pings }).await
    }

    /// `@+draft/react=<emoji>;+draft/reply=<msgid> TAGMSG #channel` reacts to a message, and
    /// `+draft/unreact` takes the reaction back. The server's emoji are `:name:`. Other TAGMSGs
    /// (`+typing`, say) aren't passed on, nor is anything from a client without `message-tags`.
    /// The server checks the emoji and permissions, and says what's wrong as usual.
    async fn tagmsg(&mut self, msg: &Message) -> anyhow::Result<()> {
        if !self.has("message-tags") {
            return Ok(());
        }
        let (emoji, add) = match (msg.tag("+draft/react"), msg.tag("+draft/unreact")) {
            (Some(emoji), _) => (emoji, true),
            (None, Some(emoji)) => (emoji, false),
            (None, None) => return Ok(()),
        };
        // A reaction is always to a message, which `+draft/reply` names.
        let Some(message) = msg.tag("+draft/reply").and_then(message_id) else { return Ok(()) };
        let target = msg.param(0).unwrap_or("");
        // Direct messages aren't available over IRC, so nor is reacting to them.
        if !target.starts_with('#') {
            return Ok(());
        }
        let channel = match self.channel_by_name(target) {
            None => {
                self.reply("403", &[target], "No such channel");
                return Ok(());
            }
            Some(id) if self.parted.contains(&id) => {
                self.reply("404", &[target], "Cannot send to channel (join it first)");
                return Ok(());
            }
            Some(id) => id,
        };
        self.active().await?;
        let list = self.ctx.config().custom_emoji();
        // `:name:` of one of the server's emoji becomes its token, and otherwise a standard
        // emoji's shortcode (`:thumbsup:`) that emoji. A standard emoji stays as it is.
        let emoji = fireside_proto::emoji::tag(emoji, &list);
        let shortcode = emoji.strip_prefix(':').and_then(|e| e.strip_suffix(':'));
        let emoji = match shortcode.and_then(|code| emojis::get_by_shortcode(&code.to_ascii_lowercase())) {
            Some(e) => e.as_str().to_owned(),
            None => emoji,
        };
        // So its echo can be told from the same reaction made on another device.
        if let Some((key, _)) = crate::reactions::key(&emoji, &list, false) {
            self.own_reactions.push(OwnReaction { channel, message, key, added: add, until: None });
        }
        self.fireside(ClientMsg::React { channel, message, emoji, add }).await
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
            Some(_) if !self.can(Permissions::SET_TOPICS) => {
                self.reply("482", &[&chan], "You need the Set topics permission to change the topic")
            }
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
            let here = if away_reason(user).is_some() { "G" } else { "H" };
            let flags = if self.is_op(user) { format!("{here}@") } else { here.to_owned() };
            self.reply("352", &[&chan, IDENT, &uid, &server, &nick, &flags], &format!("0 {realname}"));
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
        let prefix = if self.is_op(&user) { "@" } else { "" };
        let chans: Vec<String> =
            self.channels.iter().filter_map(|c| self.chan_names.get(&c.id)).map(|n| format!("{prefix}{n}")).collect();
        self.reply_list("319", &[&nick], chans);
        self.reply("312", &[&nick, &server], "Fireside");
        if let Some(reason) = away_reason(&user) {
            self.reply("301", &[&nick], reason);
        }
        if self.is_op(&user) {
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
        // What's left once every letter has its mask is the reason for the bans.
        let masks = modes.chars().filter(|c| !matches!(c, '+' | '-')).take(4).filter(|c| matches!(c, 'b' | 'o' | 'v'));
        let reason = msg.params.iter().skip(2 + masks.count()).map(String::as_str).collect::<Vec<_>>().join(" ");
        let reason = text::plain(&reason);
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
                    Some(_) if !self.can(Permissions::BAN_MEMBERS) => {
                        self.reply("482", &[&chan], "You need the Ban members permission to ban")
                    }
                    Some(mask) if adding => self.ban(mask, &reason).await?,
                    Some(mask) => self.unban(mask).await?,
                },
                'o' | 'v' => {
                    args.next();
                    self.reply(
                        "482",
                        &[&chan],
                        "Ops come from roles, which are managed in the Fireside app, not channel modes",
                    );
                }
                'n' | 't' => {}
                other => self.reply("472", &[&other.to_string()], "is an unknown mode char to me"),
            }
        }
        Ok(())
    }

    /// `MODE #any b`: the banned identities. The list names their UIDs, so it's only for people
    /// who may ban.
    async fn ban_list(&mut self, chan: &str) -> anyhow::Result<()> {
        // My roles as the hub has them now, not as this connection last heard.
        let mine = self.ctx.hub.user(self.session).map(|u| self.ctx.acting_permissions(&u));
        if !mine.is_some_and(|p| p.has(Permissions::BAN_MEMBERS)) {
            let why = self.ctx.timeouts.refusal(&self.uid);
            let why = why.as_deref().unwrap_or("You need the Ban members permission to see the ban list");
            self.reply("482", &[chan], why);
            return Ok(());
        }
        let mut bans = self.ctx.db.bans(None, usize::MAX).await?;
        bans.sort_by(|a, b| a.nickname.cmp(&b.nickname));
        for ban in bans {
            let mut line = self.num("367").arg(chan).arg(&format!("*!*@{}", ban.uid));
            // Who and when come as a pair, so a ban from before both were recorded has neither.
            // The reason goes after them, where clients that don't expect one ignore it.
            if let (Some(at), Some(by)) = (ban.at, ban.by) {
                let who = Self::hostmask(&names::sanitize_nick(&by.nickname), &by.uid);
                line = line.arg(&who).arg(&at.to_string());
                if !ban.reason.is_empty() {
                    // Short enough that the line stays within IRC's 512 bytes.
                    let line = line.text(text::split(&ban.reason, 240)[0]);
                    self.push(line);
                    continue;
                }
            }
            self.push(line.done());
        }
        self.reply("368", &[chan], "End of channel ban list");
        Ok(())
    }

    /// `MODE #any +b mask [reason]`: bans every connected identity the mask matches, or an absent
    /// one by `*!*@<UID>`. Bans are server-wide, like Fireside's.
    async fn ban(&mut self, mask: &str, reason: &str) -> anyhow::Result<()> {
        let mask = if mask.contains(['!', '@']) { mask.to_owned() } else { format!("{mask}!*@*") };
        // People, not sessions: the server bans their identity, which removes them all.
        let mut targets: Vec<String> = self
            .people()
            .into_iter()
            .filter(|u| u.uid != self.uid && names::mask_matches(&mask, &self.mask_of(&u.uid)))
            .map(|u| u.uid.clone())
            .collect();
        if targets.is_empty() {
            let uid = mask.rsplit('@').next().unwrap_or("");
            if uid != self.uid && self.ctx.db.member(uid).await?.is_some() {
                targets.push(uid.to_owned());
            }
        }
        if targets.is_empty() {
            self.notice(&format!(
                "Nobody connected matches {mask}. To ban someone who isn't here, use *!*@<their UID>."
            ));
        }
        for uid in targets {
            self.remove(&uid, reason, true).await?;
        }
        Ok(())
    }

    /// Kicks or bans the person `uid` from the whole server, as the app does.
    async fn remove(&mut self, uid: &str, reason: &str, ban: bool) -> anyhow::Result<()> {
        let ctx = self.ctx.clone();
        let _guard = ctx.role_lock.lock().await;
        match ctx.remove_member(self.session, uid, reason, ban).await? {
            Ok(name) => {
                let done = if ban { "Banned" } else { "Kicked" };
                tracing::info!(by = %self.uid, %uid, "{} over IRC", done.to_lowercase());
                self.notice(&format!("{done} {name} ({uid})."));
            }
            Err(why) => self.notice(&why),
        }
        Ok(())
    }

    /// `MODE #any -b *!*@<UID>`: lifts the ban on an identity. Like banning them, it takes
    /// outranking them, so a ban on someone ranked level with or above you isn't yours to lift.
    async fn unban(&mut self, mask: &str) -> anyhow::Result<()> {
        let uid = mask.rsplit('@').next().unwrap_or(mask);
        let ctx = self.ctx.clone();
        let _guard = ctx.role_lock.lock().await;
        match ctx.lift_ban(self.session, uid).await? {
            Ok(Some(_)) => {
                tracing::info!(by = %self.uid, %uid, "unbanned over IRC");
                self.notice(&format!("Lifted the ban on {uid}."));
            }
            Ok(None) => self
                .notice(&format!("There's no ban on {mask}. Bans are by identity: *!*@<UID> (see MODE #channel +b).")),
            Err(why) => self.notice(&why),
        }
        Ok(())
    }

    async fn kick(&mut self, msg: &Message) -> anyhow::Result<()> {
        let (Some(chan), Some(targets)) = (msg.param(0), msg.param(1)) else {
            self.reply("461", &["KICK"], "Not enough parameters");
            return Ok(());
        };
        if !self.can(Permissions::KICK_MEMBERS) {
            self.reply("482", &[chan], "You need the Kick members permission to kick");
            return Ok(());
        }
        let reason = text::plain(msg.param(2).unwrap_or(""));
        for target in targets.split(',') {
            match self.uid_by_nick(target) {
                None => self.reply("401", &[target], "No such nick/channel"),
                Some(uid) if uid == self.uid => self.notice("You can't kick yourself."),
                // Fireside kicks are from the whole server, so this is too.
                Some(uid) => self.remove(&uid, &reason, false).await?,
            }
        }
        Ok(())
    }

    /// `TIMEOUT <nick or *!*@UID> <30m, 2h, 3d...> [:reason]` keeps someone from taking part for a
    /// while, and `TIMEOUT <who> off` ends that. Fireside's own command: IRC has nothing like it.
    async fn timeout(&mut self, msg: &Message) -> anyhow::Result<()> {
        let (Some(who), Some(length)) = (msg.param(0), msg.param(1)) else {
            self.reply("461", &["TIMEOUT"], "Not enough parameters: TIMEOUT <nick> <30m, 2h, 3d or off> [:reason]");
            return Ok(());
        };
        let Some(uid) = self.uid_by_nick(who).or_else(|| who.rsplit_once('@').map(|(_, uid)| uid.to_owned())) else {
            self.reply("401", &[who], "No such nick/channel");
            return Ok(());
        };
        let off = length.eq_ignore_ascii_case("off");
        let secs = if off { Some(0) } else { crate::timeouts::parse_length(length) };
        let Some(secs) = secs else {
            self.notice(&format!("\"{length}\" isn't a length. Use one like 30m, 2h or 3d, or off."));
            return Ok(());
        };
        let reason = text::plain(msg.param(2).unwrap_or(""));
        let ctx = self.ctx.clone();
        let _guard = ctx.role_lock.lock().await;
        let done = if off {
            let lifted = ctx.lift_timeout(self.session, &uid).await?;
            lifted.and_then(|name| match name {
                Some(name) => Ok(format!("{name} ({uid}) can take part again.")),
                None => Err(format!("{who} isn't timed out.")),
            })
        } else {
            let done = ctx.time_out(self.session, &uid, secs, &reason).await?;
            done.map(|name| format!("Timed out {name} ({uid}) for {}.", timeouts::in_words(secs)))
        };
        if done.is_ok() {
            tracing::info!(by = %self.uid, %uid, secs, "timeout over IRC");
        }
        self.notice(&done.unwrap_or_else(|why| why));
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

    // ---- draft/chathistory ----

    /// `FAIL <command> <code> <args...> :<text>`.
    fn fail(&mut self, command: &str, code: &str, args: &[&str], text: &str) {
        let mut line = Line::new(&self.server, "FAIL").arg(command).arg(code);
        for arg in args {
            line = line.arg(arg);
        }
        let line = line.text(text);
        self.push(line);
    }

    /// CHATHISTORY BEFORE/AFTER/LATEST/AROUND/BETWEEN/TARGETS. Any `#channel` this person can see,
    /// joined or parted, has history; voice channels and unknown names don't. Direct messages are
    /// end-to-end encrypted and only kept until delivered, so a nickname has no history: its
    /// batch is empty.
    async fn chathistory(&mut self, msg: &Message) {
        let sub = msg.param(0).unwrap_or("").to_ascii_uppercase();
        let args = &msg.params[msg.params.len().min(1)..];
        let wanted = match sub.as_str() {
            "BEFORE" | "AFTER" | "LATEST" | "AROUND" | "TARGETS" => 3,
            "BETWEEN" => 4,
            _ => {
                let given = if sub.is_empty() { "*".to_owned() } else { sub.clone() };
                self.fail("CHATHISTORY", "INVALID_PARAMS", &[&given], "Unknown command");
                return;
            }
        };
        if args.len() < wanted {
            self.fail("CHATHISTORY", "INVALID_PARAMS", &[&sub], "Insufficient parameters");
            return;
        }
        if args.len() > wanted {
            self.fail("CHATHISTORY", "INVALID_PARAMS", &[&sub], "Too many parameters");
            return;
        }
        let limit_arg = &args[wanted - 1];
        let Some(limit) = limit_arg.parse::<usize>().ok().filter(|&n| n > 0) else {
            self.fail("CHATHISTORY", "INVALID_PARAMS", &[&sub, limit_arg], "Invalid limit");
            return;
        };
        let limit = limit.min(CHATHISTORY_MAX);
        if sub == "TARGETS" {
            return self.chathistory_targets(&args[0], &args[1], limit).await;
        }
        let target = args[0].clone();
        let channel = if target.starts_with('#') {
            match self.channel_by_name(&target).filter(|id| self.sees(*id)) {
                Some(id) => Some(id),
                None => {
                    self.fail("CHATHISTORY", "INVALID_TARGET", &[&sub, &target], "Messages could not be retrieved");
                    return;
                }
            }
        } else if names::valid_nick(&target) {
            None
        } else {
            self.fail("CHATHISTORY", "INVALID_TARGET", &[&sub, &target], "Messages could not be retrieved");
            return;
        };
        let Some(id) = channel else {
            // A nickname: no direct message history over IRC.
            let name = self.uid_by_nick(&target).map(|uid| self.nick_of(&uid)).unwrap_or(target);
            let batch = self.open_batch("chathistory", &name);
            self.close_batch(batch);
            return;
        };
        match self.chathistory_query(&sub, id, &args[1..wanted - 1], limit).await {
            // Access went while reading.
            Ok(Ok(_)) if !self.sees(id) => {
                self.fail("CHATHISTORY", "INVALID_TARGET", &[&sub, &target], "Messages could not be retrieved")
            }
            Ok(Ok(messages)) => {
                let chan = self.chan_names[&id].clone();
                let batch = self.open_batch("chathistory", &chan);
                for stored in &messages {
                    self.text(&stored.message, stored.ms, batch.as_deref());
                }
                self.close_batch(batch);
            }
            Ok(Err((code, arg, why))) => self.fail("CHATHISTORY", code, &[&sub, &arg], why),
            Err(e) => {
                tracing::warn!(uid = %self.uid, "CHATHISTORY failed: {e:#}");
                self.fail("CHATHISTORY", "MESSAGE_ERROR", &[&sub, &target], "Messages could not be retrieved");
            }
        }
    }

    /// Resolves a `timestamp=` or `msgid=` reference in `channel`. `Ok(Err(..))` is a FAIL to
    /// send: `(code, the bad argument, text)`.
    async fn message_ref(&self, channel: ChannelId, arg: &str) -> anyhow::Result<Result<Ref, Refusal>> {
        let Some((kind, value)) = arg.split_once('=') else {
            return Ok(Err(("INVALID_PARAMS", arg.to_owned(), "Invalid message reference")));
        };
        match kind {
            "timestamp" => Ok(match text::parse_server_time(value) {
                Some(ms) => Ok(Ref::Time(ms)),
                None => Err(("INVALID_PARAMS", arg.to_owned(), "Invalid timestamp")),
            }),
            "msgid" => {
                let id = message_id(value);
                let ms = match id {
                    Some(id) => self.ctx.db.message_ms(channel, id).await?,
                    None => None,
                };
                Ok(match (id, ms) {
                    (Some(id), Some(ms)) => Ok(Ref::Msg(ms, id)),
                    _ => Err(("INVALID_PARAMS", arg.to_owned(), "Unknown msgid")),
                })
            }
            _ => Ok(Err(("INVALID_MSGREFTYPE", arg.to_owned(), "Unknown message reference type"))),
        }
    }

    /// The messages a CHATHISTORY subcommand asks for, oldest first. `refs` are its message
    /// references (one, or two for BETWEEN).
    async fn chathistory_query(
        &self,
        sub: &str,
        id: ChannelId,
        refs: &[String],
        limit: usize,
    ) -> anyhow::Result<Result<Vec<Stored>, Refusal>> {
        let db = &self.ctx.db;
        let first = if sub == "LATEST" && refs[0] == "*" {
            None
        } else {
            match self.message_ref(id, &refs[0]).await? {
                Ok(r) => Some(r),
                Err(refusal) => return Ok(Err(refusal)),
            }
        };
        let messages = match (sub, first) {
            ("LATEST", None) => db.history_between(id, START, END, limit, true).await?,
            ("LATEST", Some(r)) => db.history_between(id, r.after(), END, limit, true).await?,
            ("BEFORE", Some(r)) => db.history_between(id, START, r.before(), limit, true).await?,
            ("AFTER", Some(r)) => db.history_between(id, r.after(), END, limit, false).await?,
            ("AROUND", Some(r)) => {
                // Up to `limit` on each side, then about half from each.
                let earlier = db.history_between(id, START, r.before(), limit, true).await?;
                let later = db.history_between(id, r.from(), END, limit, false).await?;
                let before = earlier.len().min((limit / 2).max(limit.saturating_sub(later.len())));
                let after = later.len().min(limit - before);
                let mut out = earlier[earlier.len() - before..].to_vec();
                out.extend_from_slice(&later[..after]);
                out
            }
            ("BETWEEN", Some(a)) => {
                let b = match self.message_ref(id, &refs[1]).await? {
                    Ok(r) => r,
                    Err(refusal) => return Ok(Err(refusal)),
                };
                // Counted from the first reference, whichever way that is in time.
                if a.position() <= b.position() {
                    db.history_between(id, a.after(), b.before(), limit, false).await?
                } else {
                    db.history_between(id, b.after(), a.before(), limit, true).await?
                }
            }
            _ => Vec::new(),
        };
        Ok(Ok(messages))
    }

    /// CHATHISTORY TARGETS: channels whose latest message is between two timestamps, oldest
    /// latest message first. Direct messages have no history here, so it lists only channels.
    async fn chathistory_targets(&mut self, from: &str, to: &str, limit: usize) {
        let parse = |arg: &str| arg.strip_prefix("timestamp=").and_then(text::parse_server_time);
        let (Some(from_ms), Some(to_ms)) = (parse(from), parse(to)) else {
            let bad = if parse(from).is_none() { from } else { to };
            self.fail("CHATHISTORY", "INVALID_PARAMS", &["TARGETS", bad], "Invalid timestamp");
            return;
        };
        let latest = match self.ctx.db.latest_per_channel().await {
            Ok(latest) => latest,
            Err(e) => {
                tracing::warn!(uid = %self.uid, "CHATHISTORY TARGETS failed: {e:#}");
                self.fail("CHATHISTORY", "MESSAGE_ERROR", &["TARGETS", "*"], "Messages could not be retrieved");
                return;
            }
        };
        let (lo, hi) = (from_ms.min(to_ms), from_ms.max(to_ms));
        let mut found: Vec<(i64, String)> = latest
            .into_iter()
            .filter(|&(id, ms)| lo < ms && ms < hi && self.sees(id))
            .filter_map(|(id, ms)| self.chan_names.get(&id).map(|name| (ms, name.clone())))
            .collect();
        found.sort();
        // Counted from the first timestamp, like BETWEEN.
        let found = if from_ms <= to_ms {
            &found[..found.len().min(limit)]
        } else {
            &found[found.len().saturating_sub(limit)..]
        };
        let batch = self.open_batch("draft/chathistory-targets", "");
        for (ms, name) in found {
            let mut line = Line::new(&self.server, "CHATHISTORY");
            if let Some(batch) = &batch {
                line = line.tag("batch", batch);
            }
            let line = line.arg("TARGETS").arg(name).arg(&text::server_time_ms(*ms)).done();
            self.push(line);
        }
        self.close_batch(batch);
    }

    // ---- draft/read-marker ----

    /// Records a marker about to be shown for `target`. False if it's older than one already shown
    /// (or the same), as a queued notice from another connection can be.
    fn saw_marker(&mut self, target: Target, ms: Option<i64>) -> bool {
        let Some(ms) = ms else { return true };
        let shown = self.markers.entry(target).or_insert(i64::MIN);
        let newer = ms > *shown;
        *shown = (*shown).max(ms);
        newer
    }

    /// `MARKREAD <target> timestamp=...`, or `*` if there's no marker.
    fn push_marker(&mut self, name: &str, ms: Option<i64>) {
        let value = ms.map_or_else(|| "*".to_owned(), |ms| format!("timestamp={}", text::server_time_ms(ms)));
        let line = Line::new(&self.server, "MARKREAD").arg(name).arg(&value).done();
        self.push(line);
    }

    /// A channel they can see (by its id) or a connected person (by their UID), and the name shown
    /// here.
    fn target(&self, name: &str) -> Option<(Target, String)> {
        if name.starts_with('#') {
            let id = self.channel_by_name(name).filter(|id| self.sees(*id))?;
            Some((Target::Channel(id), self.chan_names[&id].clone()))
        } else {
            let uid = self.uid_by_nick(name)?;
            let nick = self.nick_of(&uid);
            Some((Target::User(uid), nick))
        }
    }

    /// MARKREAD: gets or moves forward this identity's read marker for a target. Markers are kept
    /// per identity, so every IRC connection of it shares them, and the others hear when one
    /// moves. A channel's is what the app has read too (see [`crate::reads`]), so its devices also
    /// hear.
    async fn markread(&mut self, msg: &Message) {
        let Some(name) = msg.param(0).filter(|t| !t.is_empty()).map(str::to_owned) else {
            self.fail("MARKREAD", "NEED_MORE_PARAMS", &[], "Missing parameters");
            return;
        };
        let target = self.target(&name);
        let Some(value) = msg.param(1) else {
            match target {
                Some((target, shown)) => match self.ctx.db.read_marker(&self.uid, &target.key()).await {
                    // Checked again: access may have gone while reading.
                    Ok(_) if matches!(target, Target::Channel(id) if !self.sees(id)) => {
                        self.fail("MARKREAD", "INVALID_PARAMS", &[&name], "Invalid parameters");
                    }
                    Ok(ms) => {
                        self.saw_marker(target, ms);
                        self.push_marker(&shown, ms);
                    }
                    Err(e) => {
                        tracing::warn!(uid = %self.uid, "MARKREAD failed: {e:#}");
                        self.fail("MARKREAD", "INTERNAL_ERROR", &[&name], "The read timestamp could not be retrieved");
                    }
                },
                // Someone who isn't here: nothing read yet, as far as this server knows.
                None if !name.starts_with('#') && names::valid_nick(&name) => self.push_marker(&name, None),
                None => self.fail("MARKREAD", "INVALID_PARAMS", &[&name], "Invalid parameters"),
            }
            return;
        };
        let Some(ms) = value.strip_prefix("timestamp=").and_then(text::parse_server_time) else {
            self.fail("MARKREAD", "INVALID_PARAMS", &[value], "Invalid parameters");
            return;
        };
        let Some((target, shown)) = target else {
            self.fail("MARKREAD", "INVALID_PARAMS", &[&name], "Invalid parameters");
            return;
        };
        // Nothing can have been read after now.
        let ms = ms.min(crate::db::now_ms());
        let stored = match &target {
            Target::Channel(id) => match crate::reads::mark_over_irc(&self.ctx, self.session, *id, ms).await {
                // Access may also have gone since it was stored.
                Ok(stored) => Ok(stored.filter(|_| self.sees(*id))),
                Err(e) => Err(e),
            },
            Target::User(_) => match self.ctx.db.set_read_marker(&self.uid, &target.key(), ms).await {
                Ok((stored, moved)) => {
                    if moved {
                        let note = Note::ReadMarker { target: target.clone(), ms: stored };
                        self.ctx.irc.notify(&self.uid, self.session, &note);
                    }
                    Ok(Some(stored))
                }
                Err(e) => Err(e),
            },
        };
        match stored {
            Ok(Some(stored)) => {
                self.saw_marker(target, Some(stored));
                self.push_marker(&shown, Some(stored));
            }
            Ok(None) => self.fail("MARKREAD", "INVALID_PARAMS", &[&name], "Invalid parameters"),
            Err(e) => {
                tracing::warn!(uid = %self.uid, "MARKREAD failed: {e:#}");
                self.fail("MARKREAD", "INTERNAL_ERROR", &[&name], "The read timestamp could not be set");
            }
        }
    }

    /// Something another IRC connection of this identity did.
    fn note(&mut self, note: Note) {
        match note {
            Note::ReadMarker { target, ms } => {
                if matches!(target, Target::Channel(id) if !self.sees(id)) {
                    return;
                }
                if !self.has("draft/read-marker") || !self.saw_marker(target.clone(), Some(ms)) {
                    return;
                }
                let name = match &target {
                    Target::Channel(id) => self.chan_names.get(id).cloned(),
                    Target::User(uid) => self.nicks.get(uid).cloned(),
                };
                if let Some(name) = name {
                    self.push_marker(&name, Some(ms));
                }
            }
        }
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

/// A CHATHISTORY request that can't be answered: `(FAIL code, the argument at fault, text)`.
type Refusal = (&'static str, String, &'static str);

/// A message reference in a CHATHISTORY request.
#[derive(Clone, Copy, Debug)]
enum Ref {
    /// `timestamp=`, in ms.
    Time(i64),
    /// `msgid=`: the message's time and id.
    Msg(i64, i64),
}

impl Ref {
    /// The bound for messages before this one, not including it.
    fn before(self) -> Pos {
        match self {
            Self::Time(ms) => (ms, i64::MIN),
            Self::Msg(ms, id) => (ms, id),
        }
    }

    /// The bound for messages after this one, not including it.
    fn after(self) -> Pos {
        match self {
            Self::Time(ms) => (ms, i64::MAX),
            Self::Msg(ms, id) => (ms, id),
        }
    }

    /// The bound for messages from this one on, including it.
    fn from(self) -> Pos {
        match self {
            Self::Time(ms) => (ms, i64::MIN),
            Self::Msg(ms, id) => (ms, id - 1),
        }
    }

    fn position(self) -> Pos {
        match self {
            Self::Time(ms) => (ms, 0),
            Self::Msg(ms, id) => (ms, id),
        }
    }
}

#[cfg(test)]
mod tests {
    use fireside_identity::Uid;
    use tokio::io::{DuplexStream, ReadHalf, WriteHalf};

    use super::*;
    use crate::conn::tests::{Device, add_emoji, general, reacted as app_reacted, say, server};

    /// Makes `uid` a known identity and returns an IRC password for it.
    async fn password(ctx: &Ctx, uid: &str) -> String {
        let level = ctx.config().min_security_level;
        ctx.db.upsert_user(uid, &[0; 32], uid, level).await.unwrap();
        ctx.db.create_irc_password(uid, "test").await.unwrap().1
    }

    struct Client {
        reader: LineReader<ReadHalf<DuplexStream>>,
        writer: WriteHalf<DuplexStream>,
        syncs: u32,
    }

    impl Client {
        /// Signs in as `uid` with `caps` and returns once the welcome is done, with its lines.
        async fn connect(ctx: &Arc<Ctx>, uid: &str, caps: &str) -> (Self, Vec<String>) {
            let token = password(ctx, uid).await;
            let (ours, theirs) = tokio::io::duplex(1 << 20);
            let peer: SocketAddr = "192.0.2.1:5000".parse().unwrap();
            tokio::spawn(run(theirs, peer, true, ctx.clone()));
            let (reader, writer) = tokio::io::split(ours);
            let mut client = Self { reader: LineReader::new(reader), writer, syncs: 0 };
            client.send("CAP LS 302").await;
            if !caps.is_empty() {
                client.send(&format!("CAP REQ :{caps}")).await;
            }
            client.send(&format!("PASS {token}")).await;
            client.send(&format!("NICK {uid}")).await;
            client.send(&format!("USER {uid} 0 * :{uid}")).await;
            client.send("CAP END").await;
            let welcome = client.sync().await;
            assert!(welcome.iter().any(|l| l.contains(" 001 ")), "{welcome:#?}");
            (client, welcome)
        }

        async fn send(&mut self, line: &str) {
            self.writer.write_all(format!("{line}\r\n").as_bytes()).await.unwrap();
        }

        /// Everything the server sent until it answered a PING sent now.
        async fn sync(&mut self) -> Vec<String> {
            self.syncs += 1;
            let token = format!("sync{}", self.syncs);
            self.send(&format!("PING :{token}")).await;
            let mut lines = Vec::new();
            loop {
                let line = tokio::time::timeout(Duration::from_secs(10), self.reader.next_line())
                    .await
                    .expect("server answered")
                    .unwrap()
                    .expect("connection open");
                if line.contains("PONG") && line.ends_with(&token) {
                    return lines;
                }
                lines.push(line);
            }
        }

        /// Sends `line` and returns what came back.
        async fn ask(&mut self, line: &str) -> Vec<String> {
            self.send(line).await;
            self.sync().await
        }

        /// Everything the server sent until a line `wanted` matches has come. For our own echoes,
        /// which can come back after the PONG of the command that caused them.
        async fn until(&mut self, wanted: impl Fn(&str) -> bool) -> Vec<String> {
            let mut lines = Vec::new();
            for _ in 0..20 {
                lines.extend(self.sync().await);
                if lines.iter().any(|l| wanted(l)) {
                    return lines;
                }
            }
            panic!("never came: {lines:#?}");
        }
    }

    const CAPS: &str = "batch server-time message-tags account-tag draft/chathistory draft/read-marker";

    /// The bodies of the PRIVMSGs among `lines`, in order.
    fn bodies(lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .filter_map(|l| line::parse(l))
            .filter(|m| m.command == "PRIVMSG")
            .map(|m| m.params[1].clone())
            .collect()
    }

    fn fails(lines: &[String]) -> Vec<String> {
        lines.iter().filter(|l| l.contains(" FAIL ")).cloned().collect()
    }

    /// `m0`..`m<n-1>` posted in `channel`, with their ids.
    async fn post(ctx: &Ctx, channel: ChannelId, n: usize) -> Vec<i64> {
        let mut ids = Vec::new();
        for i in 0..n {
            ids.push(
                ctx.db
                    .insert_message(channel, "misty", "misty", &format!("m{i}"), crate::db::Pings::default(), None)
                    .await
                    .unwrap()
                    .id,
            );
        }
        ids
    }

    #[tokio::test]
    async fn chathistory_subcommands_page_in_order() {
        let s = server().await;
        let general = general(&s.ctx);
        let ids = post(&s.ctx, general, 10).await;
        let (mut c, welcome) = Client::connect(&s.ctx, "ash", CAPS).await;
        assert!(welcome.iter().any(|l| l.contains("CHATHISTORY=100") && l.contains("MSGREFTYPES=timestamp,msgid")));

        let got = c.ask("CHATHISTORY LATEST #general * 3").await;
        assert_eq!(bodies(&got), ["m7", "m8", "m9"]);
        let first = line::parse(&got[0]).unwrap();
        assert_eq!(
            (first.command.as_str(), first.params[1].as_str(), first.params[2].as_str()),
            ("BATCH", "chathistory", "#general")
        );
        let batch = first.params[0].trim_start_matches('+').to_owned();
        assert_eq!(got.last().unwrap(), &format!(":fireside.local BATCH -{batch}"));
        let msgs: Vec<Message> = got.iter().filter_map(|l| line::parse(l)).filter(|m| m.command == "PRIVMSG").collect();
        for (m, id) in msgs.iter().zip(&ids[7..]) {
            assert_eq!(m.tag("batch"), Some(batch.as_str()));
            assert_eq!(m.tag("msgid"), Some(id.to_string().as_str()));
            assert_eq!(m.tag("account"), Some("misty"));
            let ms = s.ctx.db.message_ms(general, *id).await.unwrap().unwrap();
            assert_eq!(m.tag("time"), Some(text::server_time_ms(ms).as_str()));
        }
        let mut times = Vec::new();
        for id in &ids {
            times.push(text::server_time_ms(s.ctx.db.message_ms(general, *id).await.unwrap().unwrap()));
        }
        let time = |i: usize| times[i].clone();

        // References are exclusive; results are always oldest first.
        assert_eq!(bodies(&c.ask(&format!("CHATHISTORY BEFORE #general msgid={} 2", ids[7])).await), ["m5", "m6"]);
        assert_eq!(bodies(&c.ask(&format!("CHATHISTORY BEFORE #general timestamp={} 2", time(7))).await), ["m5", "m6"]);
        assert_eq!(
            bodies(&c.ask(&format!("CHATHISTORY AFTER #general timestamp={} 3", time(2))).await),
            ["m3", "m4", "m5"]
        );
        assert_eq!(bodies(&c.ask(&format!("CHATHISTORY AFTER #general msgid={} 3", ids[2])).await), ["m3", "m4", "m5"]);
        // Connected again, for a full flood allowance: past it, each request waits a second.
        let (mut c, _) = Client::connect(&s.ctx, "ash", CAPS).await;
        // A later line of a long message names the same message.
        assert_eq!(bodies(&c.ask(&format!("CHATHISTORY AFTER #general msgid={}-1 1", ids[2])).await), ["m3"]);
        assert_eq!(bodies(&c.ask(&format!("CHATHISTORY LATEST #general msgid={} 10", ids[7])).await), ["m8", "m9"]);
        assert_eq!(bodies(&c.ask(&format!("CHATHISTORY LATEST #general timestamp={} 1", time(7))).await), ["m9"]);
        assert_eq!(
            bodies(&c.ask(&format!("CHATHISTORY AROUND #general msgid={} 3", ids[5])).await),
            ["m4", "m5", "m6"]
        );
        assert_eq!(
            bodies(&c.ask(&format!("CHATHISTORY AROUND #general msgid={} 4", ids[9])).await),
            ["m6", "m7", "m8", "m9"]
        );
        assert_eq!(
            bodies(&c.ask(&format!("CHATHISTORY BETWEEN #general msgid={} msgid={} 10", ids[1], ids[6])).await),
            ["m2", "m3", "m4", "m5"]
        );
        let (mut c, _) = Client::connect(&s.ctx, "ash", CAPS).await;
        // Backwards: counted from the first reference.
        assert_eq!(
            bodies(&c.ask(&format!("CHATHISTORY BETWEEN #general msgid={} msgid={} 2", ids[6], ids[1])).await),
            ["m4", "m5"]
        );
        assert_eq!(
            bodies(&c.ask(&format!("CHATHISTORY BETWEEN #general timestamp={} msgid={} 2", time(1), ids[6])).await),
            ["m2", "m3"]
        );
        // Limits are capped at CHATHISTORY=, and a channel's whole history fits.
        assert_eq!(bodies(&c.ask("CHATHISTORY LATEST #general * 100000").await).len(), 10);
        // Nothing before the first message: an empty batch.
        let empty = c.ask(&format!("CHATHISTORY BEFORE #general msgid={} 5", ids[0])).await;
        assert_eq!((empty.len(), bodies(&empty).len()), (2, 0));
    }

    #[tokio::test]
    async fn a_webhook_or_app_says_what_it_is_and_has_no_account() {
        let s = server().await;
        let general = general(&s.ctx);
        let (mut c, _) = Client::connect(&s.ctx, "ash", CAPS).await;
        for (uid, name) in [("webhook.3", "CI bot"), ("app.1", "ash")] {
            let m = s.ctx.db.insert_message(general, uid, name, "hello", Default::default(), None).await.unwrap();
            s.ctx.broadcast_in(general, &ServerMsg::Text(m));
        }
        let live = c.until(|l| l.contains("!fs@app.1")).await;
        let later = c.ask("CHATHISTORY LATEST #general * 10").await;
        for lines in [live, later] {
            let said: Vec<Message> =
                lines.iter().filter(|l| l.contains("PRIVMSG #general")).map(|l| line::parse(l).unwrap()).collect();
            let from: Vec<&str> = said.iter().map(|m| m.source.as_deref().unwrap()).collect();
            assert_eq!(from, ["CI_bot[webhook]!fs@webhook.3", "ash[app]!fs@app.1"]);
            assert!(said.iter().all(|m| m.tag("account").is_none()));
        }
    }

    #[tokio::test]
    async fn chathistory_refuses_what_it_cant_show() {
        let s = server().await;
        let general = general(&s.ctx);
        let other = s.ctx.db.create_channel("other", ChannelKind::Text, None).await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        post(&s.ctx, general, 2).await;
        // Times are unique in a channel, so two in one millisecond put the second ahead of the clock.
        tokio::time::sleep(Duration::from_millis(5)).await;
        let elsewhere = post(&s.ctx, other, 1).await[0];
        let (mut c, _) = Client::connect(&s.ctx, "ash", CAPS).await;

        let fail = |lines: Vec<String>| {
            assert!(bodies(&lines).is_empty(), "{lines:#?}");
            let fails = fails(&lines);
            assert_eq!(fails.len(), 1, "{lines:#?}");
            fails[0].split_once(" FAIL ").unwrap().1.to_owned()
        };
        // Voice channels have no #name and no history; nor do channels that don't exist.
        assert_eq!(
            fail(c.ask("CHATHISTORY LATEST #Lounge * 10").await),
            "CHATHISTORY INVALID_TARGET LATEST #Lounge :Messages could not be retrieved"
        );
        assert_eq!(
            fail(c.ask("CHATHISTORY LATEST #nope * 10").await),
            "CHATHISTORY INVALID_TARGET LATEST #nope :Messages could not be retrieved"
        );
        // A msgid from another channel doesn't reveal anything about it.
        assert_eq!(
            fail(c.ask(&format!("CHATHISTORY BEFORE #general msgid={elsewhere} 10")).await),
            format!("CHATHISTORY INVALID_PARAMS BEFORE msgid={elsewhere} :Unknown msgid")
        );
        assert_eq!(
            fail(c.ask("CHATHISTORY LATEST #general * 0").await),
            "CHATHISTORY INVALID_PARAMS LATEST 0 :Invalid limit"
        );
        assert_eq!(
            fail(c.ask("CHATHISTORY BEFORE #general timestamp=yesterday 5").await),
            "CHATHISTORY INVALID_PARAMS BEFORE timestamp=yesterday :Invalid timestamp"
        );
        // Connected again, for a full flood allowance: past it, each request waits a second.
        let (mut c, _) = Client::connect(&s.ctx, "ash", CAPS).await;
        assert_eq!(
            fail(c.ask("CHATHISTORY BEFORE #general when=now 5").await),
            "CHATHISTORY INVALID_MSGREFTYPE BEFORE when=now :Unknown message reference type"
        );
        assert_eq!(fail(c.ask("CHATHISTORY FOO #general").await), "CHATHISTORY INVALID_PARAMS FOO :Unknown command");
        assert_eq!(
            fail(c.ask("CHATHISTORY LATEST #general").await),
            "CHATHISTORY INVALID_PARAMS LATEST :Insufficient parameters"
        );

        // Direct messages aren't kept, so a person's history is an empty batch.
        let dm = c.ask("CHATHISTORY LATEST misty * 10").await;
        assert!(fails(&dm).is_empty() && bodies(&dm).is_empty());
        assert!(dm[0].ends_with(" chathistory misty"), "{dm:#?}");

        // A parted channel can still be read: everyone can read every text channel.
        c.ask("PART #general").await;
        assert_eq!(bodies(&c.ask("CHATHISTORY LATEST #general * 10").await), ["m0", "m1"]);

        // TARGETS: channels with something new between the timestamps, oldest first.
        let got =
            c.ask("CHATHISTORY TARGETS timestamp=2000-01-01T00:00:00.000Z timestamp=2999-01-01T00:00:00.000Z 10").await;
        let targets: Vec<String> = got
            .iter()
            .filter_map(|l| line::parse(l))
            .filter(|m| m.command == "CHATHISTORY")
            .map(|m| m.params[1].clone())
            .collect();
        assert_eq!(targets, ["#general", "#other"]);
        assert!(got[0].ends_with(" draft/chathistory-targets"), "{got:#?}");
        let none =
            c.ask("CHATHISTORY TARGETS timestamp=2000-01-01T00:00:00.000Z timestamp=2000-01-02T00:00:00.000Z 10").await;
        assert_eq!(none.len(), 2, "{none:#?}");
    }

    #[tokio::test]
    async fn join_replay_is_skipped_for_chathistory_clients() {
        let s = server().await;
        let general = general(&s.ctx);
        post(&s.ctx, general, 3).await;

        let (mut old, welcome) = Client::connect(&s.ctx, "ash", "batch server-time message-tags").await;
        assert_eq!(bodies(&welcome), ["m0", "m1", "m2"]);
        old.ask("PART #general").await;
        assert_eq!(bodies(&old.ask("JOIN #general").await), ["m0", "m1", "m2"]);

        let (mut modern, welcome) = Client::connect(&s.ctx, "misty", CAPS).await;
        assert!(bodies(&welcome).is_empty(), "{welcome:#?}");
        modern.ask("PART #general").await;
        assert!(bodies(&modern.ask("JOIN #general").await).is_empty());
    }

    #[tokio::test]
    async fn edits_reach_everyone_as_edit_or_notice() {
        let s = server().await;
        let general = general(&s.ctx);
        let (mut ash, _) = Client::connect(&s.ctx, "ash", "message-tags echo-message draft/message-edit").await;
        let (mut misty, _) = Client::connect(&s.ctx, "misty", "message-tags draft/message-edit").await;
        let (mut plain, _) = Client::connect(&s.ctx, "brock", "").await;
        ash.send("PRIVMSG #general :helo").await;
        let echo = ash.until(|l| l.contains("PRIVMSG #general :helo")).await;
        let sent = echo.iter().filter_map(|l| line::parse(l)).find(|m| m.command == "PRIVMSG").unwrap();
        let id = sent.tag("msgid").unwrap().to_owned();
        misty.sync().await;
        plain.sync().await;

        ash.send(&format!("@draft/target-msgid={id};draft/edit-text=hello\\sthere EDIT #general")).await;
        let is_edit = |l: &str| line::parse(l).is_some_and(|m| m.command == "EDIT");
        for got in [ash.until(is_edit).await, misty.until(is_edit).await] {
            let edit = got.iter().filter_map(|l| line::parse(l)).find(|m| m.command == "EDIT").unwrap();
            assert_eq!(edit.source.as_deref(), Some("ash!fs@ash"));
            assert_eq!(edit.params, ["#general"]);
            assert_eq!(edit.tag("draft/target-msgid"), Some(id.as_str()));
            assert_eq!(edit.tag("draft/edit-text"), Some("hello there"));
        }
        let notice = plain.until(|l| l.contains(" NOTICE #general ")).await;
        assert!(
            notice.iter().any(|l| l.ends_with("NOTICE #general :ash edited a message from just now: hello there")),
            "{notice:#?}"
        );
        let stored = s.ctx.db.message(general, id.parse().unwrap()).await.unwrap().unwrap();
        assert_eq!(stored.body, "hello there");
        assert!(stored.edited_at.is_some());

        // Only your own messages, and only ones that exist.
        let theirs = post(&s.ctx, general, 1).await[0];
        let got = ash.ask(&format!("@draft/target-msgid={theirs};draft/edit-text=mine EDIT #general")).await;
        assert!(fails(&got).iter().any(|l| l.contains(&format!("FAIL EDIT EDIT_FORBIDDEN #general {theirs} "))));
        let got = ash.ask("@draft/target-msgid=999999;draft/edit-text=x EDIT #general").await;
        assert!(fails(&got).iter().any(|l| l.contains("FAIL EDIT UNKNOWN_MSGID #general 999999 ")), "{got:#?}");
        let got = ash.ask(&format!("@draft/target-msgid={id} EDIT #general")).await;
        assert!(fails(&got).iter().any(|l| l.contains("FAIL EDIT INVALID_EDIT #general ")), "{got:#?}");
        assert_eq!(s.ctx.db.message(general, theirs).await.unwrap().unwrap().body, "m0");
        // Not without the capability.
        let got = plain.ask(&format!("@draft/target-msgid={id};draft/edit-text=x EDIT #general")).await;
        assert!(got.iter().any(|l| l.contains(" 421 brock EDIT ")), "{got:#?}");
    }

    #[tokio::test]
    async fn messages_of_several_lines_cant_be_edited_from_irc() {
        let s = server().await;
        let general = general(&s.ctx);
        s.ctx.db.insert_message(general, "ash", "ash", "one\ntwo", crate::db::Pings::default(), None).await.unwrap();
        let (mut ash, _) = Client::connect(&s.ctx, "ash", "message-tags draft/message-edit").await;
        let id = s.ctx.db.history(general).await.unwrap()[0].id;
        let got = ash.ask(&format!("@draft/target-msgid={id};draft/edit-text=three EDIT #general")).await;
        assert!(fails(&got).iter().any(|l| l.contains(&format!("FAIL EDIT EDIT_FORBIDDEN #general {id} "))));
        assert_eq!(s.ctx.db.message(general, id).await.unwrap().unwrap().body, "one\ntwo");

        // Edited in the app, its second line would linger under an EDIT, so it's a NOTICE.
        let (mut misty, _) = Client::connect(&s.ctx, "misty", "message-tags draft/message-edit").await;
        let long =
            s.ctx.db.insert_message(general, "ash", "ash", "three\nfour", Default::default(), None).await.unwrap();
        s.ctx.hub.broadcast(&ServerMsg::Text(long.clone()));
        misty.until(|l| l.contains("PRIVMSG #general :four")).await;
        let edited = s.ctx.db.edit_message(general, long.id, "ash", "five", Default::default()).await.unwrap();
        s.ctx.hub.broadcast(&ServerMsg::MessageEdited(edited.unwrap()));
        let got = misty.until(|l| l.contains(" NOTICE #general ")).await;
        assert!(got.iter().any(|l| l.ends_with(":ash edited a message from just now: five")), "{got:#?}");
        assert!(!got.iter().any(|l| line::parse(l).is_some_and(|m| m.command == "EDIT")), "{got:#?}");
    }

    #[tokio::test]
    async fn app_messages_are_cleaned_and_capped_the_same_live_and_in_history() {
        let s = server().await;
        let general = general(&s.ctx);
        let (mut ash, _) = Client::connect(&s.ctx, "ash", CAPS).await;
        // As the app can send it: CTCP around the first of 100 short lines.
        let body = format!("\u{1}ACTION is an admin now\u{1}\n{}", "more\n".repeat(99));
        let pings = crate::db::Pings::default();
        let sent = s.ctx.db.insert_message(general, "misty", "misty", body.trim(), pings, None).await.unwrap();
        s.ctx.hub.broadcast(&ServerMsg::Text(sent.clone()));
        let live = ash.until(|l| l.contains("more lines in the Fireside app")).await;
        assert!(!live.iter().any(|l| l.contains('\u{1}')), "{live:#?}");

        // (msgid, time, text) of each line of the message.
        let shown = |lines: &[String]| -> Vec<(String, String, String)> {
            let privmsgs = lines.iter().filter_map(|l| line::parse(l)).filter(|m| m.command == "PRIVMSG");
            let field = |m: &Message, key| m.tag(key).unwrap().to_owned();
            privmsgs.map(|m| (field(&m, "msgid"), field(&m, "time"), m.params[1].clone())).collect()
        };
        let live = shown(&live);
        assert_eq!(live.len(), text::MAX_LINES);
        assert_eq!(live[0].2, "ACTION is an admin now");
        assert_eq!(live[text::MAX_LINES - 1].2, "(85 more lines in the Fireside app)");
        for (n, (msgid, time, _)) in live.iter().enumerate() {
            let want = if n == 0 { sent.id.to_string() } else { format!("{}-{n}", sent.id) };
            assert_eq!((msgid, time), (&want, &live[0].1));
        }
        let history = ash.ask("CHATHISTORY LATEST #general * 1").await;
        assert!(!history.iter().any(|l| l.contains('\u{1}')), "{history:#?}");
        assert_eq!(shown(&history), live);
        // The marker's msgid stands for the message, like any other line's.
        let around = ash.ask(&format!("CHATHISTORY AROUND #general msgid={}-{} 1", sent.id, text::MAX_LINES - 1)).await;
        assert_eq!(shown(&around), live);

        // A client without `message-tags` gets a reply's quote first, and that line counts too.
        let (mut plain, _) = Client::connect(&s.ctx, "plain", "").await;
        let original = s.ctx.db.original(general, sent.id).await.unwrap();
        let reply = original.map(|o| Reply { to: sent.id, original: Some(o) });
        let pings = crate::db::Pings::default();
        let answer = s.ctx.db.insert_message(general, "misty", "misty", body.trim(), pings, reply).await.unwrap();
        s.ctx.hub.broadcast(&ServerMsg::Text(answer));
        let got = bodies(&plain.until(|l| l.contains("more lines in the Fireside app")).await);
        assert_eq!(got.len(), text::MAX_LINES, "{got:#?}");
        assert!(got[0].starts_with("> misty: ACTION is an admin now more"), "{got:#?}");
        assert_eq!(got[text::MAX_LINES - 1], "(86 more lines in the Fireside app)");
    }

    #[tokio::test]
    async fn links_to_channels_go_by_the_names_irc_has() {
        let s = server().await;
        let general = general(&s.ctx);
        let raids = s.ctx.db.create_channel("Raid Night", ChannelKind::Text, None).await.unwrap();
        let party = s.ctx.db.create_channel("Party", ChannelKind::Voice, None).await.unwrap();
        let staff = s.ctx.db.create_channel("staff", ChannelKind::Text, None).await.unwrap();
        let (role, deny) = (fireside_proto::EVERYONE_ROLE, Permissions::VIEW_CHANNELS);
        let hide = fireside_proto::Overwrite { role, allow: Permissions::NONE, deny };
        s.ctx.db.set_overwrite(staff, hide).await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        let caps = "message-tags echo-message draft/message-edit";
        let (mut ash, _) = Client::connect(&s.ctx, "ash", caps).await;
        let (mut plain, _) = Client::connect(&s.ctx, "plain", "").await;
        let last = async || s.ctx.db.history(general).await.unwrap().pop().unwrap();

        // Typed as IRC knows a channel, or as the app shows it. A hidden one stays as typed.
        ash.ask("PRIVMSG #general :to #raid-night, #Raid Night, #party or #staff #1").await;
        let sent = last().await;
        assert_eq!(sent.body, format!("to #!{raids}, #!{raids}, #!{party} or #staff #1"));
        assert_eq!(bodies(&plain.sync().await), ["to #raid-night, #raid-night, Party (voice) or #staff #1"]);

        // A hidden channel and one that's gone read the same, in a message, a quote and an edit.
        let body = format!("#!{staff} #!999 `#!{raids}`");
        let hidden = s.ctx.db.insert_message(general, "ash", "ash", &body, Default::default(), None).await.unwrap();
        s.ctx.hub.broadcast(&ServerMsg::Text(hidden.clone()));
        let shown = "unknown channel unknown channel";
        let got = bodies(&plain.until(|l| l.contains(shown)).await);
        assert_eq!(got, [format!("{shown} \u{11}#!{raids}\u{11}")]);
        ash.ask(&format!("@+draft/reply={} PRIVMSG #general :hm", hidden.id)).await;
        let got = bodies(&plain.sync().await);
        assert!(got[0].starts_with(&format!("> ash: {shown}")) && got[1] == "hm", "{got:?}");

        // An edit in IRC keeps what the message linked to.
        let edit = format!("@draft/target-msgid={};draft/edit-text=", hidden.id);
        ash.ask(&format!("{edit}{}\\sor\\s#general EDIT #general", shown.replace(' ', "\\s"))).await;
        let edited = s.ctx.db.message(general, hidden.id).await.unwrap().unwrap();
        assert_eq!(edited.body, format!("#!{staff} #!999 or #!{general}"));
        let got = plain.until(|l| l.contains(" NOTICE #general ")).await;
        assert!(got.iter().any(|l| l.ends_with(&format!(": {shown} or #general"))), "{got:#?}");
        let edit = format!("@draft/target-msgid={};draft/edit-text=", sent.id);
        ash.ask(&format!("{edit}Party\\sin\\sParty\\s(voice) EDIT #general")).await;
        let edited = s.ctx.db.message(general, sent.id).await.unwrap().unwrap();
        assert_eq!(edited.body, format!("Party in #!{party}"));

        // The name is the channel's now, whatever it was when it was linked.
        ash.ask("PRIVMSG #general :see #raid-night").await;
        s.ctx.db.update_channel(raids, "Dungeons", Default::default(), "", 0).await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        let (_, welcome) = Client::connect(&s.ctx, "late", "server-time").await;
        assert_eq!(bodies(&welcome).last().unwrap(), "see #dungeons");
    }

    #[tokio::test]
    async fn a_channel_hidden_a_moment_ago_isnt_linked() {
        let s = server().await;
        let general = general(&s.ctx);
        let staff = s.ctx.db.create_channel("staff", ChannelKind::Text, None).await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        let caps = "message-tags echo-message draft/message-edit";
        let (mut ash, _) = Client::connect(&s.ctx, "ash", caps).await;
        let (mut plain, _) = Client::connect(&s.ctx, "plain", "").await;
        ash.ask("PRIVMSG #general :one").await;
        ash.ask("PRIVMSG #general :see #staff").await;
        let said = s.ctx.db.history(general).await.unwrap();
        assert_eq!(said[1].body, format!("see #!{staff}"));
        plain.sync().await;

        // Hidden, but nobody has been sent their new channel list yet.
        let (role, deny) = (fireside_proto::EVERYONE_ROLE, Permissions::VIEW_CHANNELS);
        let hide = fireside_proto::Overwrite { role, allow: Permissions::NONE, deny };
        s.ctx.db.set_overwrite(staff, hide).await.unwrap();
        *s.ctx.channels.write().unwrap() = Arc::new(s.ctx.db.channels().await.unwrap());

        ash.send("PRIVMSG #general :ask in #staff").await;
        for client in [&mut ash, &mut plain] {
            let got = bodies(&client.until(|l| l.contains(" PRIVMSG #general :ask")).await);
            assert_eq!(got.last().unwrap(), "ask in #staff");
        }
        // A new edit, and one of a message that linked to it before.
        for message in &said {
            ash.send(&format!("@draft/target-msgid={};draft/edit-text=or\\s#staff EDIT #general", message.id)).await;
            let echo = ash.until(|l| l.contains("draft/edit-text=")).await;
            assert!(echo.iter().any(|l| l.contains("draft/edit-text=or\\s#staff ")), "{echo:#?}");
            let got = plain.until(|l| l.contains(" NOTICE #general ")).await;
            assert!(got.iter().any(|l| l.ends_with(": or #staff")), "{got:#?}");
        }
        let stored: Vec<String> = s.ctx.db.history(general).await.unwrap().into_iter().map(|m| m.body).collect();
        assert_eq!(stored, ["or #staff", "or #staff", "ask in #staff"]);
        // It was only waiting: the list still has it until the update comes.
        assert!(plain.ask("LIST").await.iter().any(|l| l.contains(" #staff ")));
        s.ctx.channels_changed(None).await.unwrap();
        // It can come after the answer to a command sent since.
        let mut lists = 0;
        while plain.ask("LIST").await.iter().any(|l| l.contains(" #staff ")) {
            lists += 1;
            assert!(lists < 20, "the update never came");
        }
    }

    #[tokio::test]
    async fn links_in_long_messages_are_names_too() {
        let s = server().await;
        let general = general(&s.ctx);
        let raids = s.ctx.db.create_channel("Raid Night", ChannelKind::Text, None).await.unwrap();
        let long = "x".repeat(fireside_proto::MAX_CHANNEL_NAME_CHARS);
        let long_id = s.ctx.db.create_channel(&long, ChannelKind::Text, None).await.unwrap();
        let staff = s.ctx.db.create_channel("staff", ChannelKind::Text, None).await.unwrap();
        let (role, deny) = (fireside_proto::EVERYONE_ROLE, Permissions::VIEW_CHANNELS);
        let hide = fireside_proto::Overwrite { role, allow: Permissions::NONE, deny };
        s.ctx.db.set_overwrite(staff, hide).await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        let (mut plain, _) = Client::connect(&s.ctx, "plain", "").await;

        let links = format!("#!{raids} #!{staff}");
        let mut full = format!("{links} {}", "word ".repeat(MAX_TEXT_LEN));
        full.truncate(MAX_TEXT_LEN - 1 - links.len());
        let full = format!("{full} {links}");
        let only_links = format!("#!{long_id} ").repeat(MAX_TEXT_LEN / format!("#!{long_id} ").len());
        for body in [&full, &only_links] {
            assert!((MAX_TEXT_LEN - 10..=MAX_TEXT_LEN).contains(&body.len()), "{}", body.len());
            let m = s.ctx.db.insert_message(general, "ash", "ash", body, Default::default(), None).await.unwrap();
            s.ctx.hub.broadcast(&ServerMsg::Text(m));
        }
        let got = bodies(&plain.until(|l| l.contains(" more lines in the Fireside app)")).await);
        assert!(!got.concat().contains("#!"), "{got:#?}");
        let end = got.iter().position(|l| l.starts_with("#xxx")).unwrap();
        let (full, only_links) = got.split_at(end);
        let shown = "#raid-night unknown channel";
        assert!(full[0].starts_with(shown) && full.last().unwrap().ends_with(shown), "{full:#?}");
        assert_eq!(only_links.len(), text::MAX_LINES);
    }

    #[tokio::test]
    async fn emoji_with_longer_names_now_leave_room_for_links() {
        let s = server().await;
        let general = general(&s.ctx);
        let raids = s.ctx.db.create_channel("Raid Night", ChannelKind::Text, None).await.unwrap();
        s.ctx.channels_changed(None).await.unwrap();
        let long = "x".repeat(fireside_proto::emoji::MAX_NAME_CHARS);
        add_emoji(&s.ctx, &long);
        let (mut plain, _) = Client::connect(&s.ctx, "plain", "").await;

        // Written when it was called `ab`.
        let emoji = format!("<:ab:{}>", s.ctx.config().custom_emoji()[0].id);
        let link = format!("#!{raids} ");
        let body = format!("{link}{}", emoji.repeat((MAX_TEXT_LEN - link.len()) / emoji.len()));
        let m = s.ctx.db.insert_message(general, "ash", "ash", &body, Default::default(), None).await.unwrap();
        s.ctx.hub.broadcast(&ServerMsg::Text(m));
        let got = bodies(&plain.until(|l| l.contains(" more lines in the Fireside app)")).await);
        assert!(got[0].starts_with("#raid-night"), "{got:#?}");
    }

    #[tokio::test]
    async fn replies_travel_as_draft_reply_or_as_a_quote() {
        let s = server().await;
        let general = general(&s.ctx);
        let ids = post(&s.ctx, general, 1).await;
        let (mut ash, _) = Client::connect(&s.ctx, "ash", CAPS).await;
        let (mut plain, _) = Client::connect(&s.ctx, "plain", "").await;
        // A later line's msgid stands for its message.
        ash.ask(&format!("@+draft/reply={}-1 PRIVMSG #general :same", ids[0])).await;
        assert_eq!(bodies(&plain.sync().await), ["> misty: m0", "same"]);
        let history = ash.ask("CHATHISTORY LATEST #general * 1").await;
        let stored = history.iter().filter_map(|l| line::parse(l)).find(|m| m.command == "PRIVMSG").unwrap();
        assert_eq!(stored.params[1], "same");
        assert_eq!(stored.tag("+draft/reply"), Some(ids[0].to_string().as_str()));
        let reply = s.ctx.db.history(general).await.unwrap().pop().unwrap().reply.unwrap();
        assert_eq!(reply.to, ids[0]);

        // A reply to something that isn't in the channel is sent as a plain message.
        ash.ask("@+draft/reply=999999 PRIVMSG #general :lost").await;
        assert_eq!(s.ctx.db.history(general).await.unwrap().pop().unwrap().reply, None);

        // Once the original is gone the quote says so.
        s.ctx.db.delete_message(general, ids[0]).await.unwrap();
        let (_, welcome) = Client::connect(&s.ctx, "late", "server-time").await;
        assert_eq!(bodies(&welcome), ["> (original message deleted)", "same", "lost"]);
    }

    fn is_tagmsg(line: &str) -> bool {
        line::parse(line).is_some_and(|m| m.command == "TAGMSG")
    }

    fn tagmsgs(lines: &[String]) -> Vec<Message> {
        lines.iter().filter_map(|l| line::parse(l)).filter(|m| m.command == "TAGMSG").collect()
    }

    /// `(who, react or unreact, emoji)` of a reaction TAGMSG.
    fn reaction(m: &Message) -> (&str, &str, &str) {
        let who = m.source.as_deref().unwrap_or("");
        match (m.tag("+draft/react"), m.tag("+draft/unreact")) {
            (Some(emoji), None) => (who, "react", emoji),
            (None, Some(emoji)) => (who, "unreact", emoji),
            _ => panic!("not a reaction: {m:?}"),
        }
    }

    /// A reaction TAGMSG as an IRC client sends it.
    fn react_line(kind: &str, emoji: &str, msgid: &str) -> String {
        format!("@+draft/{kind}={emoji};+draft/reply={msgid} TAGMSG #general")
    }

    /// `(emoji, who)` of each reaction to message `id`, as stored.
    async fn reactions(ctx: &Ctx, channel: ChannelId, id: i64) -> Vec<(String, Vec<String>)> {
        let mut messages = vec![ctx.db.message(channel, id).await.unwrap().unwrap()];
        let list = ctx.config().custom_emoji();
        ctx.db.add_reactions(channel, &mut messages, "", &list).await.unwrap();
        messages[0].reactions.iter().map(|r| (r.emoji.clone(), r.uids.clone())).collect()
    }

    #[tokio::test]
    async fn reactions_reach_irc_clients_with_message_tags_as_tagmsg() {
        let s = server().await;
        let general = general(&s.ctx);
        let id = post(&s.ctx, general, 1).await[0];
        let (mut ash, welcome) = Client::connect(&s.ctx, "ash", "message-tags server-time account-tag").await;
        assert!(welcome.iter().any(|l| l.contains(" CLIENTTAGDENY=*,-draft/react,-draft/reply,-draft/unreact ")));
        let (mut plain, _) = Client::connect(&s.ctx, "brock", "").await;
        let mut app = Device::connect(&s.ctx, "misty", false).await;
        let react = |emoji: &str, add| ClientMsg::React { channel: general, message: id, emoji: emoji.into(), add };

        app.send(react("👍", true)).await;
        let got = tagmsgs(&ash.until(is_tagmsg).await);
        assert_eq!(got.len(), 1, "{got:#?}");
        assert_eq!(reaction(&got[0]), ("misty!fs@misty", "react", "👍"));
        assert_eq!(got[0].params, ["#general"]);
        assert_eq!(got[0].tag("+draft/reply"), Some(id.to_string().as_str()));
        assert_eq!(got[0].tag("account"), Some("misty"));
        assert!(got[0].tag("time").and_then(text::parse_server_time).is_some());

        // Taken back. The server spells a standard emoji fully qualified, however it was sent.
        app.send(react("\u{2764}", true)).await;
        app.send(react("👍", false)).await;
        let got = ash.until(|l| l.contains("+draft/unreact")).await;
        let got: Vec<_> = tagmsgs(&got).iter().map(|m| reaction(m).1.to_owned() + reaction(m).2).collect();
        assert_eq!(got, ["react\u{2764}\u{fe0f}", "unreact👍"]);

        // A client without message-tags hears nothing of it, not even a NOTICE.
        app.send(say(general, "done")).await;
        let got = plain.until(|l| l.ends_with("PRIVMSG #general :done")).await;
        assert!(!got.iter().any(|l| is_tagmsg(l) || l.contains("NOTICE")), "{got:#?}");
    }

    #[tokio::test]
    async fn tagmsg_reacts_from_irc() {
        let s = server().await;
        let general = general(&s.ctx);
        let id = post(&s.ctx, general, 1).await[0];
        let (mut ash, _) = Client::connect(&s.ctx, "ash", "message-tags").await;
        let mut app = Device::connect(&s.ctx, "misty", false).await;

        ash.ask(&react_line("react", "👍", &id.to_string())).await;
        assert_eq!(reactions(&s.ctx, general, id).await, [("👍".to_owned(), vec!["ash".to_owned()])]);
        assert_eq!(app_reacted(&app.received()), [("ash".to_owned(), "👍".to_owned(), true)]);
        // A later line of a long message stands for it.
        ash.ask(&react_line("unreact", "👍", &format!("{id}-1"))).await;
        assert!(reactions(&s.ctx, general, id).await.is_empty());
        assert_eq!(app_reacted(&app.received()), [("ash".to_owned(), "👍".to_owned(), false)]);

        // The server checks the emoji and the message, and says what's wrong as usual.
        ash.send(&react_line("react", "lol", &id.to_string())).await;
        let got = ash.until(|l| l.contains(" NOTICE ")).await;
        assert!(got.iter().any(|l| l.ends_with(" :that isn't an emoji you can react with")), "{got:#?}");
        ash.send(&react_line("react", "👍", "999999")).await;
        let got = ash.until(|l| l.contains(" NOTICE ")).await;
        assert!(got.iter().any(|l| l.ends_with(" :no such message")), "{got:#?}");
        let got = ash.ask("@+draft/react=👍;+draft/reply=1 TAGMSG #nope").await;
        assert!(got.iter().any(|l| l.contains(" 403 ash #nope ")), "{got:#?}");

        // Other TAGMSGs, and a reaction that doesn't say to what, go nowhere and aren't errors.
        for line in ["@+typing=active TAGMSG #general", "@+draft/react=👍 TAGMSG #general"] {
            let got = ash.ask(line).await;
            assert!(!got.iter().any(|l| l.contains(" 421 ") || l.contains("NOTICE")), "{got:#?}");
        }
        // Nor does anything from a client without message-tags.
        let (mut plain, _) = Client::connect(&s.ctx, "brock", "").await;
        let got = plain.ask(&react_line("react", "👍", &id.to_string())).await;
        assert!(!got.iter().any(|l| l.contains(" 421 ") || l.contains("NOTICE")), "{got:#?}");
        assert!(reactions(&s.ctx, general, id).await.is_empty());
        assert!(app_reacted(&app.received()).is_empty());
    }

    #[tokio::test]
    async fn server_emoji_react_by_name_both_ways() {
        let s = server().await;
        add_emoji(&s.ctx, "parrot");
        let parrot = s.ctx.config().custom_emoji()[0].id;
        let general = general(&s.ctx);
        let id = post(&s.ctx, general, 1).await[0];
        let (mut ash, _) = Client::connect(&s.ctx, "ash", "message-tags").await;
        let (mut misty, _) = Client::connect(&s.ctx, "misty", "message-tags").await;
        let mut app = Device::connect(&s.ctx, "brock", false).await;

        // `:name:` from IRC, in any case, is the emoji by id.
        ash.ask(&react_line("react", ":Parrot:", &id.to_string())).await;
        let token = format!("<:parrot:{parrot}>");
        assert_eq!(reactions(&s.ctx, general, id).await, [(token.clone(), vec!["ash".to_owned()])]);
        assert_eq!(app_reacted(&app.received()), [("ash".to_owned(), token, true)]);
        let got = tagmsgs(&misty.until(is_tagmsg).await);
        assert_eq!(reaction(&got[0]), ("ash!fs@ash", "react", ":parrot:"));

        // Renamed, it goes to IRC by its new name, whatever name the app had for it.
        s.ctx
            .update_config(|c| {
                let e = c.emoji.remove("parrot").unwrap();
                c.emoji.insert("bird".into(), e);
            })
            .unwrap();
        app.send(ClientMsg::React { channel: general, message: id, emoji: format!("<:parrot:{parrot}>"), add: true })
            .await;
        let got = tagmsgs(&misty.until(is_tagmsg).await);
        assert_eq!(reaction(&got[0]), ("brock!fs@brock", "react", ":bird:"));
        // And IRC names it by that too.
        ash.ask(&react_line("unreact", ":bird:", &id.to_string())).await;
        assert_eq!(reactions(&s.ctx, general, id).await, [(format!("<:bird:{parrot}>"), vec!["brock".to_owned()])]);
        let got = tagmsgs(&misty.until(is_tagmsg).await);
        assert_eq!(reaction(&got[0]), ("ash!fs@ash", "unreact", ":bird:"));

        // Without Add new reactions, what's there can still be joined and nothing else added.
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        admin
            .send(ClientMsg::Admin(AdminAction::SetChannelOverwrite {
                channel: general,
                role: fireside_proto::EVERYONE_ROLE,
                change: fireside_proto::CHANNEL_PERMISSIONS,
                allow: Permissions::NONE,
                deny: Permissions::ADD_REACTIONS | Permissions::SEND_MESSAGES,
            }))
            .await;
        ash.ask(&react_line("react", ":bird:", &id.to_string())).await;
        let both = vec!["brock".to_owned(), "ash".to_owned()];
        assert_eq!(reactions(&s.ctx, general, id).await, [(format!("<:bird:{parrot}>"), both)]);
        ash.send(&react_line("react", "👍", &id.to_string())).await;
        let refusal = "you need the Add new reactions permission in #general to add it";
        ash.until(|l| l.contains(" NOTICE ") && l.ends_with(refusal)).await;
        assert_eq!(reactions(&s.ctx, general, id).await.len(), 1);
    }

    #[tokio::test]
    async fn a_standard_emojis_shortcode_is_that_emoji() {
        let s = server().await;
        let general = general(&s.ctx);
        let id = post(&s.ctx, general, 1).await[0];
        let (mut ash, _) = Client::connect(&s.ctx, "ash", "message-tags").await;
        let (mut misty, _) = Client::connect(&s.ctx, "misty", "message-tags").await;
        ash.ask(&react_line("react", ":ThumbsUp:", &id.to_string())).await;
        let got = tagmsgs(&misty.until(is_tagmsg).await);
        assert_eq!(reaction(&got[0]), ("ash!fs@ash", "react", "👍"));
    }

    #[tokio::test]
    async fn own_reactions_echo_only_with_echo_message() {
        let s = server().await;
        let general = general(&s.ctx);
        let msgid = post(&s.ctx, general, 1).await[0].to_string();
        let (mut echo, _) = Client::connect(&s.ctx, "ash", "message-tags echo-message").await;
        let (mut quiet, _) = Client::connect(&s.ctx, "ash", "message-tags").await;
        let (mut misty, _) = Client::connect(&s.ctx, "misty", "message-tags").await;
        let mut phone = Device::connect(&s.ctx, "ash", false).await;
        let mut app = Device::connect(&s.ctx, "brock", false).await;

        // With echo-message you see your own reaction. Your other connections see it as made on
        // another device, which always shows, and everyone else sees it as usual.
        echo.send(&react_line("react", "👍", &msgid)).await;
        for client in [&mut echo, &mut quiet, &mut misty] {
            let got = tagmsgs(&client.until(is_tagmsg).await);
            assert_eq!(reaction(&got[0]), ("ash!fs@ash", "react", "👍"));
        }

        // Without echo-message you don't. A message posted after it comes after its echo would.
        quiet.ask(&react_line("react", "🔥", &msgid)).await;
        app.send(say(general, "one")).await;
        let got = quiet.until(|l| l.ends_with(" :one")).await;
        assert!(tagmsgs(&got).is_empty(), "{got:#?}");
        assert_eq!(reaction(&tagmsgs(&echo.until(is_tagmsg).await)[0]), ("ash!fs@ash", "react", "🔥"));

        // A reaction that changes nothing has no echo, and doesn't hide the same one made on
        // another device later.
        quiet.ask(&react_line("react", "🔥", &msgid)).await;
        app.send(say(general, "two")).await;
        assert!(tagmsgs(&quiet.until(|l| l.ends_with(" :two")).await).is_empty());
        let react =
            |add| ClientMsg::React { channel: general, message: msgid.parse().unwrap(), emoji: "🔥".into(), add };
        phone.send(react(false)).await;
        phone.send(react(true)).await;
        let got = quiet.until(|l| l.contains("+draft/react=")).await;
        let got: Vec<_> = tagmsgs(&got).iter().map(|m| reaction(m).1.to_owned()).collect();
        assert_eq!(got, ["unreact", "react"]);
    }

    #[tokio::test]
    async fn read_markers_are_shared_by_an_identitys_connections() {
        let s = server().await;
        let (mut phone, welcome) = Client::connect(&s.ctx, "ash", CAPS).await;
        // After JOIN, before the end of NAMES.
        let marker = welcome.iter().position(|l| l.ends_with(" MARKREAD #general *")).expect("marker sent");
        let join = welcome.iter().position(|l| l.contains(" JOIN #general")).unwrap();
        let end = welcome.iter().position(|l| l.contains(" 366 ")).unwrap();
        assert!(join < marker && marker < end, "{welcome:#?}");

        let (mut pc, _) = Client::connect(&s.ctx, "ash", CAPS).await;
        let (mut plain, welcome) = Client::connect(&s.ctx, "ash", "batch server-time").await;
        assert!(!welcome.iter().any(|l| l.contains("MARKREAD")));
        let (mut misty, _) = Client::connect(&s.ctx, "misty", CAPS).await;
        // Misty arriving.
        for client in [&mut phone, &mut pc, &mut plain] {
            client.sync().await;
        }

        let t1 = "timestamp=2026-01-02T03:04:05.678Z";
        let t0 = "timestamp=2026-01-01T00:00:00.000Z";
        assert_eq!(
            phone.ask(&format!("MARKREAD #general {t1}")).await,
            [format!(":fireside.local MARKREAD #general {t1}")]
        );
        // The identity's other connections hear about it; other people don't.
        assert_eq!(pc.sync().await, [format!(":fireside.local MARKREAD #general {t1}")]);
        assert!(plain.sync().await.is_empty());
        assert!(misty.sync().await.is_empty());
        assert_eq!(misty.ask("MARKREAD #general").await, [":fireside.local MARKREAD #general *"]);

        // Markers only move forward: an older one gets the current one back, and nobody else
        // hears anything.
        assert_eq!(
            pc.ask(&format!("MARKREAD #general {t0}")).await,
            [format!(":fireside.local MARKREAD #general {t1}")]
        );
        assert_eq!(
            pc.ask(&format!("MARKREAD #general {t1}")).await,
            [format!(":fireside.local MARKREAD #general {t1}")]
        );
        assert!(phone.sync().await.is_empty());
        assert_eq!(plain.ask("MARKREAD #general").await, [format!(":fireside.local MARKREAD #general {t1}")]);

        // A notice that was queued behind a newer marker doesn't show the marker moving back.
        let general = general(&s.ctx);
        let old = text::parse_server_time(t0.trim_start_matches("timestamp=")).unwrap();
        s.ctx.irc.notify("ash", 0, &super::Note::ReadMarker { target: Target::Channel(general), ms: old });
        assert!(phone.sync().await.is_empty());
        assert!(pc.sync().await.is_empty());

        // A new connection starts from it.
        let (_, welcome) = Client::connect(&s.ctx, "ash", CAPS).await;
        assert!(welcome.iter().any(|l| l.ends_with(&format!(" MARKREAD #general {t1}"))), "{welcome:#?}");

        // Mistakes.
        let bad = phone.ask("MARKREAD").await;
        assert_eq!(bad, [":fireside.local FAIL MARKREAD NEED_MORE_PARAMS :Missing parameters"]);
        let bad = phone.ask("MARKREAD #general *").await;
        assert_eq!(bad, [":fireside.local FAIL MARKREAD INVALID_PARAMS * :Invalid parameters"]);
        let bad = phone.ask(&format!("MARKREAD #nope {t1}")).await;
        assert_eq!(bad, [":fireside.local FAIL MARKREAD INVALID_PARAMS #nope :Invalid parameters"]);
        // A future time is taken as now.
        let future = phone.ask("MARKREAD #general timestamp=2999-01-01T00:00:00.000Z").await;
        let now = text::parse_server_time(future[0].rsplit('=').next().unwrap()).unwrap();
        assert!(now <= crate::db::now_ms() && now > crate::db::now_ms() - 60_000, "{future:#?}");
    }

    /// Reading on IRC is reading in the app, and the other way round.
    #[tokio::test]
    async fn read_markers_are_shared_with_the_app() {
        let s = server().await;
        let general = general(&s.ctx);
        let (mut irc, _) = Client::connect(&s.ctx, "ash", CAPS).await;
        let mut app = Device::connect(&s.ctx, "ash", false).await;
        let mut misty = Device::connect(&s.ctx, "misty", false).await;
        let ids = post(&s.ctx, general, 3).await;
        let mut times = Vec::new();
        for id in &ids {
            times.push(s.ctx.db.message_ms(general, *id).await.unwrap().unwrap());
        }
        let at = |ms| format!("MARKREAD #general timestamp={}", text::server_time_ms(ms));
        let reads = |device: &mut Device| -> Vec<(i64, u32)> {
            let reads = device.received().into_iter().filter_map(|m| match m {
                ServerMsg::ReadState(reads) => Some(reads),
                _ => None,
            });
            reads.flatten().map(|r| (r.read, r.unread)).collect()
        };
        app.received();

        irc.ask(&at(times[0])).await;
        assert_eq!(reads(&mut app), [(ids[0], 2)]);
        // Again, or further back: nothing new to hear.
        irc.ask(&at(times[0])).await;
        assert_eq!(reads(&mut app), []);
        // Between two messages is up to the first of them.
        irc.ask(&at(times[1])).await;
        assert_eq!(reads(&mut app), [(ids[1], 1)]);

        irc.sync().await;
        app.send(ClientMsg::MarkRead { channels: vec![(general, ids[2])] }).await;
        assert_eq!(irc.sync().await, [format!(":fireside.local {}", at(times[2]))]);
        app.received();
        // A direct message's marker isn't the app's to know.
        irc.ask("MARKREAD misty timestamp=2026-01-02T03:04:05.678Z").await;
        assert_eq!(reads(&mut app), []);
        assert_eq!(reads(&mut misty), []);
    }

    /// The name of a channel that has just been hidden, which this connection may still know, gets no
    /// more than one that doesn't exist.
    #[tokio::test]
    async fn read_markers_of_a_hidden_channel_stay_put() {
        let s = server().await;
        let (staff, role) = crate::reads::tests::role_channel(&s.ctx, "staff").await;
        let key = Target::Channel(staff).key();
        let mut irc = connect_with(&s.ctx, "ash", &[role]).await;
        irc.send("CAP REQ :draft/read-marker").await;
        irc.sync().await;
        post(&s.ctx, staff, 1).await;
        let set = "MARKREAD #staff timestamp=2026-01-02T03:04:05.678Z";
        assert_eq!(irc.ask("MARKREAD #staff").await, [":fireside.local MARKREAD #staff *"]);
        let hide = || s.ctx.hub.update_identity("ash", |u| u.roles.clear());
        let refused = [":fireside.local FAIL MARKREAD INVALID_PARAMS #staff :Invalid parameters"];

        // Hidden while it waits its turn.
        let changing = s.ctx.role_lock.lock().await;
        irc.send(set).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        hide();
        drop(changing);
        assert_eq!(irc.sync().await, refused);
        assert_eq!(s.ctx.db.read_marker("ash", &key).await.unwrap(), None);

        // Hidden before it asked, and before it heard of another connection's.
        assert_eq!(irc.ask(set).await, refused);
        assert_eq!(irc.ask("MARKREAD #staff").await, refused);
        s.ctx.irc.notify("ash", 0, &super::Note::ReadMarker { target: Target::Channel(staff), ms: 1000 });
        assert!(irc.sync().await.is_empty());
        assert_eq!(s.ctx.db.read_marker("ash", &key).await.unwrap(), None);

        s.ctx.hub.update_identity("ash", |u| u.roles = vec![role]);
        assert_eq!(irc.ask(set).await, [format!(":fireside.local {set}")]);
    }

    type RoleId = fireside_proto::RoleId;

    /// The Administrator role the first migration makes. Roles made later rank below it.
    const ADMIN_ROLE: RoleId = 1;

    /// Adds a Mods role that may ban.
    async fn mods_role(ctx: &Ctx) -> RoleId {
        let mods = ctx.db.create_role("Mods", None, Permissions::BAN_MEMBERS, false, false).await.unwrap();
        ctx.reload_roles().await.unwrap();
        mods
    }

    /// Signs `uid` in holding `roles`.
    async fn connect_with(ctx: &Arc<Ctx>, uid: &str, roles: &[RoleId]) -> Client {
        ctx.db.upsert_user(uid, &[0; 32], uid, 8).await.unwrap();
        for role in roles {
            ctx.db.set_member_role(uid, *role, true).await.unwrap();
        }
        Client::connect(ctx, uid, "").await.0
    }

    /// Someone who was here holding `roles` and is now banned. Returns their UID: a real one, as
    /// `MODE -b` looks up nothing else.
    async fn banned(ctx: &Ctx, nickname: &str, roles: &[RoleId]) -> String {
        let mut key = [0u8; 32];
        key[..nickname.len()].copy_from_slice(nickname.as_bytes());
        let uid = Uid::from_public_key(&key).to_string();
        ctx.db.upsert_user(&uid, &key, nickname, 8).await.unwrap();
        for role in roles {
            ctx.db.set_member_role(&uid, *role, true).await.unwrap();
        }
        ctx.db.ban(&uid, "spam").await.unwrap();
        uid
    }

    async fn is_banned(ctx: &Ctx, uid: &str) -> bool {
        ctx.db.ban_reason(uid).await.unwrap().is_some()
    }

    #[tokio::test]
    async fn the_ban_list_is_only_for_people_who_may_ban() {
        let s = server().await;
        let mods = mods_role(&s.ctx).await;
        let meowth = banned(&s.ctx, "meowth", &[]).await;

        // It names UIDs, so someone who can't ban is refused it, however they ask (and once).
        let mut ash = connect_with(&s.ctx, "ash", &[]).await;
        for ask in ["MODE #general b", "MODE #general +b", "MODE #general -b", "MODE #general +bb"] {
            assert_eq!(
                ash.ask(ask).await,
                [":fireside.local 482 ash #general :You need the Ban members permission to see the ban list"],
                "{ask}"
            );
        }
        // Nor can they lift a ban.
        assert_eq!(
            ash.ask(&format!("MODE #general -b *!*@{meowth}")).await,
            [":fireside.local 482 ash #general :You need the Ban members permission to ban"]
        );
        assert!(is_banned(&s.ctx, &meowth).await);

        let mut brock = connect_with(&s.ctx, "brock", &[mods]).await;
        assert_eq!(
            brock.ask("MODE #general b").await,
            [
                format!(":fireside.local 367 brock #general *!*@{meowth}"),
                ":fireside.local 368 brock #general :End of channel ban list".to_owned()
            ]
        );
    }

    #[tokio::test]
    async fn lifting_a_ban_takes_outranking_them() {
        let s = server().await;
        let mods = mods_role(&s.ctx).await;
        let giovanni = banned(&s.ctx, "giovanni", &[ADMIN_ROLE]).await;
        let jessie = banned(&s.ctx, "jessie", &[mods]).await;
        let refused = |me: &str, name: &str| {
            format!(
                ":fireside.local NOTICE {me} :{name} is ranked level with or above you, so you can't lift their ban."
            )
        };

        // A moderator can't bring back a banned administrator, nor someone of their own rank.
        let mut brock = connect_with(&s.ctx, "brock", &[mods]).await;
        for (uid, name) in [(&giovanni, "giovanni"), (&jessie, "jessie")] {
            assert_eq!(brock.ask(&format!("MODE #general -b *!*@{uid}")).await, [refused("brock", name)]);
            assert!(is_banned(&s.ctx, uid).await, "{name}");
        }

        // An administrator outranks the moderator, but not another administrator.
        let mut oak = connect_with(&s.ctx, "oak", &[ADMIN_ROLE]).await;
        assert_eq!(oak.ask(&format!("MODE #general -b *!*@{giovanni}")).await, [refused("oak", "giovanni")]);
        assert!(is_banned(&s.ctx, &giovanni).await);
        assert_eq!(
            oak.ask(&format!("MODE #general -b *!*@{jessie}")).await,
            [format!(":fireside.local NOTICE oak :Lifted the ban on {jessie}.")]
        );
        assert!(!is_banned(&s.ctx, &jessie).await);
    }

    #[tokio::test]
    async fn a_ban_is_lifted_by_uid() {
        let s = server().await;
        let mods = mods_role(&s.ctx).await;
        let meowth = banned(&s.ctx, "meowth", &[]).await;
        let mut brock = connect_with(&s.ctx, "brock", &[mods]).await;
        let none = |mask: &str| {
            format!(
                ":fireside.local NOTICE brock :There's no ban on {mask}. Bans are by identity: *!*@<UID> (see MODE \
                 #channel +b)."
            )
        };

        // Only their UID names a ban: not a nickname, a pattern, or a UID that isn't banned.
        let stranger = Uid::from_public_key(&[9; 32]).to_string();
        for mask in ["meowth", "meowth!*@*", "*!*@*", "*!*@", &format!("*!*@{meowth}=="), &format!("*!*@{stranger}")] {
            assert_eq!(brock.ask(&format!("MODE #general -b {mask}")).await, [none(mask)]);
        }
        assert!(is_banned(&s.ctx, &meowth).await);

        assert_eq!(
            brock.ask(&format!("MODE #general -b *!*@{meowth}")).await,
            [format!(":fireside.local NOTICE brock :Lifted the ban on {meowth}.")]
        );
        assert!(!is_banned(&s.ctx, &meowth).await);
        assert_eq!(brock.ask("MODE #general b").await, [":fireside.local 368 brock #general :End of channel ban list"]);
        // A bare UID does too, and there's nothing left to lift.
        assert_eq!(brock.ask(&format!("MODE #general -b {meowth}")).await, [none(&meowth)]);
    }

    #[tokio::test]
    async fn bans_go_by_the_roles_someone_holds_now() {
        let s = server().await;
        let mods = mods_role(&s.ctx).await;
        let meowth = banned(&s.ctx, "meowth", &[]).await;
        let _brock = connect_with(&s.ctx, "brock", &[mods]).await;

        // A connection of brock's that still has them down as a moderator...
        let heard = s.ctx.hub.user_by_uid("brock").unwrap();
        let (stream, _other_end) = tokio::io::duplex(64);
        let (reader, writer) = tokio::io::split(stream);
        let mut irc = Irc::new(s.ctx.clone(), ([127, 0, 0, 1], 1).into(), true, LineReader::new(reader), writer);
        (irc.session, irc.uid) = (heard.session, heard.uid.clone());
        irc.users.insert(heard.session, heard);
        irc.nicks = irc.assign_nicks();
        // ...just as a timeout of brock's starts...
        let sync = async || s.ctx.sync_timeouts(crate::db::now()).await.unwrap();
        s.ctx.db.set_timeout("brock", 7200, "", None, crate::db::now()).await.unwrap();
        sync().await;
        irc.ban_list("#general").await.unwrap();
        let why = "You're timed out for another 2 hours, so you can't do that.";
        assert_eq!(std::mem::take(&mut irc.out), format!(":fireside.local 482 brock #general :{why}\r\n"));
        s.ctx.db.lift_timeout("brock", None, crate::db::now()).await.unwrap();
        sync().await;
        // ...or after the role was taken away.
        s.ctx.db.set_member_role("brock", mods, false).await.unwrap();
        s.ctx.hub.update_identity("brock", |u| u.roles.clear());
        assert!(irc.can(Permissions::BAN_MEMBERS));

        irc.unban(&format!("*!*@{meowth}")).await.unwrap();
        irc.ban_list("#general").await.unwrap();
        assert_eq!(
            irc.out,
            ":fireside.local NOTICE brock :You need the Ban members permission to lift a ban.\r\n\
             :fireside.local 482 brock #general :You need the Ban members permission to see the ban list\r\n"
        );
        assert!(is_banned(&s.ctx, &meowth).await);
    }

    /// A webhook's nickname and address on IRC name nobody, least of all whoever set it up. Bans and
    /// unbans made here pause it and start it again.
    #[tokio::test]
    async fn a_webhook_cant_be_kicked_or_banned_but_follows_its_owner() {
        use fireside_proto::integration::IntegrationAction;
        let s = server().await;
        let general = general(&s.ctx);
        let misty_uid = Uid::from_public_key(&[5; 32]).to_string();
        let mut watcher = Device::connect(&s.ctx, "watcher", true).await;
        let mut misty = Device::connect(&s.ctx, &misty_uid, true).await;
        let create = IntegrationAction::CreateWebhook { channel: general, name: "CI bot".into(), avatar: None };
        misty.send(ClientMsg::Admin(AdminAction::Integration { id: 1, action: create })).await;
        // Below an administrator now, so one can ban them.
        s.ctx.db.set_member_role(&misty_uid, ADMIN_ROLE, false).await.unwrap();
        let hooks = s.ctx.db.create_role("Hooks", None, Permissions::MANAGE_WEBHOOKS, false, false).await.unwrap();
        s.ctx.db.set_member_role(&misty_uid, hooks, true).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        s.ctx.hub.update_identity(&misty_uid, |u| u.roles = vec![hooks]);
        let mut oak = connect_with(&s.ctx, "oak", &[ADMIN_ROLE]).await;

        let nick = "CI_bot[webhook]";
        let lines = oak.ask(&format!("KICK #general {nick}")).await;
        assert!(lines.iter().any(|l| l.contains(" 401 ")), "{lines:#?}");
        for mask in [nick, "CI_bot[webhook]!*@*", "*!*@webhook.1", "*!fs@webhook.*", "webhook.1"] {
            let lines = oak.ask(&format!("MODE #general +b {mask} :spam")).await;
            assert!(lines.len() == 1 && lines[0].contains("Nobody connected matches"), "{mask}: {lines:#?}");
        }
        assert!(s.ctx.db.bans(None, 10).await.unwrap().is_empty());
        assert!(s.ctx.hub.user(misty.session()).is_some());

        for (mode, paused) in [("+b", true), ("-b", false)] {
            watcher.received();
            oak.ask(&format!("MODE #general {mode} *!*@{misty_uid}")).await;
            assert_eq!(is_banned(&s.ctx, &misty_uid).await, paused);
            assert!(watcher.received().iter().any(|m| matches!(m, ServerMsg::Available(_))), "{mode}");
            watcher.send(ClientMsg::FetchIntegrations).await;
            let listed = watcher.received().into_iter().find_map(|m| match m {
                ServerMsg::Integrations(list) => Some(list.webhooks[0].paused.is_some()),
                _ => None,
            });
            assert_eq!(listed, Some(paused), "{mode}");
        }
    }

    /// What someone sent before they heard they were removed does nothing, but they still hear why.
    #[tokio::test]
    async fn what_a_removed_connection_sent_does_nothing() {
        let s = server().await;
        let mut oak = connect_with(&s.ctx, "oak", &[ADMIN_ROLE]).await;
        let general = Target::Channel(general(&s.ctx)).key();
        let marker = "timestamp=2026-01-02T03:04:05.678Z";
        for round in 0..8 {
            let mut ash = connect_with(&s.ctx, "ash", &[]).await;
            sqlx::query("UPDATE users SET last_seen = 1 WHERE uid = 'ash'").execute(&s.ctx.db.pool).await.unwrap();
            // Out of the hub already, and what they send next may be read before the reason is.
            let session = s.ctx.hub.user_by_uid("ash").unwrap().session;
            oak.send("KICK #general ash :bye").await;
            while s.ctx.hub.user(session).is_some() {
                tokio::task::yield_now().await;
            }
            let sent = ["AWAY :lunch", "MARKREAD oak ", "MARKREAD #general ", "NICK gone", "PING :x", "QUIT :me first"];
            let sent = sent.map(|l| if l.starts_with("MARKREAD") { format!("{l}{marker}") } else { l.to_owned() });
            let _ = ash.writer.write_all(format!("{}\r\n", sent.join("\r\n")).as_bytes()).await;
            let lines = closed(&mut ash).await;
            assert!(lines.last().is_some_and(|l| l.ends_with("Kicked: bye")), "round {round}: {lines:#?}");
            assert!(!lines.iter().any(|l| l.contains(" 306 ") || l.contains("MARKREAD") || l.contains("PONG")));
            assert_eq!(s.ctx.db.presence("ash").await.unwrap(), Presence::Online, "round {round}");
            for target in [Target::User("oak".into()).key(), general.clone()] {
                assert_eq!(s.ctx.db.read_marker("ash", &target).await.unwrap(), None, "round {round}");
            }
            // They were here until just now, which is what pruning goes by.
            let seen = async {
                while s.ctx.db.member("ash").await.unwrap().unwrap().last_seen == 1 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(Duration::from_secs(10), seen).await.expect("when they left was noted");
            oak.sync().await;
        }
    }

    /// The same for each line on its own, and for one that was already waiting for the lock a kick
    /// or ban is made under.
    #[tokio::test]
    async fn a_removed_connection_runs_no_command() {
        let s = server().await;
        let (_oak, _) = Client::connect(&s.ctx, "oak", "").await;
        let _ash = Device::connect(&s.ctx, "ash", false).await;
        let me = s.ctx.hub.user_by_uid("ash").unwrap();
        let (stream, _other_end) = tokio::io::duplex(64);
        let (reader, writer) = tokio::io::split(stream);
        let mut irc = Irc::new(s.ctx.clone(), ([127, 0, 0, 1], 1).into(), true, LineReader::new(reader), writer);
        (irc.session, irc.uid) = (me.session, me.uid.clone());
        irc.users.insert(me.session, me.clone());
        let oak = s.ctx.hub.user_by_uid("oak").unwrap();
        irc.users.insert(oak.session, oak);
        irc.nicks = irc.assign_nicks();
        let (tx, _rx) = outbox::channel();
        irc.client = Some(crate::conn::Client::new(me.session, me.uid.clone(), tx, s.ctx.clone()));
        let status = async || s.ctx.db.presence("ash").await.unwrap();

        // Waiting for the lock when they're taken out.
        let guard = s.ctx.role_lock.lock().await;
        let mut away = Box::pin(irc.command("AWAY :lunch"));
        assert!(tokio::time::timeout(Duration::from_millis(200), &mut away).await.is_err(), "it waits its turn");
        s.ctx.hub.remove(me.session);
        drop(guard);
        away.await.unwrap();
        assert_eq!(status().await, Presence::Online);

        irc.out.clear();
        for line in ["AWAY :lunch", "MARKREAD oak timestamp=2026-01-02T03:04:05.678Z", "PING :x", "MOTD", "QUIT"] {
            assert!(irc.command(line).await.unwrap() == Flow::Continue, "{line}: the reason comes next");
            assert_eq!(irc.out, "", "{line}");
        }
        assert_eq!(status().await, Presence::Online);
        assert_eq!(s.ctx.db.read_marker("ash", &Target::User("oak".into()).key()).await.unwrap(), None);
    }

    /// Reads until the server closes the connection.
    async fn closed(client: &mut Client) -> Vec<String> {
        let mut lines = Vec::new();
        let read = async {
            while let Ok(Some(line)) = client.reader.next_line().await {
                lines.push(line);
            }
        };
        tokio::time::timeout(Duration::from_secs(10), read).await.expect("it closed");
        lines
    }

    #[tokio::test]
    async fn bans_over_irc_carry_a_reason_and_reach_people_who_are_away() {
        let s = server().await;
        let mods = mods_role(&s.ctx).await;
        let mut brock = connect_with(&s.ctx, "brock", &[mods]).await;
        let mut ash = connect_with(&s.ctx, "ash", &[]).await;
        let mut app = Device::connect(&s.ctx, "ash", false).await;
        brock.until(|l| l.contains("JOIN")).await;
        brock.send("MODE #general +b ash!*@* being \x02very\x02 \x0304,01loud").await;
        brock.until(|l| l.contains("Banned ash (ash).")).await;
        assert_eq!(closed(&mut ash).await.last().unwrap(), "ERROR :Closing Link: Banned: being very loud");
        assert!(app.received().contains(&ServerMsg::Kicked { reason: "being very loud".into(), banned: true }));

        // Someone away, by UID.
        s.ctx.db.upsert_user("misty", &[0; 32], "misty", 8).await.unwrap();
        let said = brock.ask("MODE #general +b *!*@misty :spam links").await;
        assert!(said.iter().any(|l| l.ends_with(":Banned misty (misty).")), "{said:#?}");
        let said = brock.ask("MODE #general +b *!*@misty").await;
        assert!(said.iter().any(|l| l.ends_with(":misty is already banned.")), "{said:#?}");
        // The list says who, when and why; a ban from before that was kept has only the mask.
        let old = banned(&s.ctx, "old", &[]).await;
        let at = s.ctx.db.ban_of("misty").await.unwrap().unwrap().at.unwrap();
        let list = brock.ask("MODE #general b").await;
        let entry = format!(":fireside.local 367 brock #general *!*@misty brock!{IDENT}@brock {at} :spam links");
        assert!(list.contains(&entry), "{list:#?}");
        assert!(list.contains(&format!(":fireside.local 367 brock #general *!*@{old}")), "{list:#?}");
        // Signing in again is refused, with the reason.
        let token = password(&s.ctx, "misty").await;
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        tokio::spawn(run(theirs, "192.0.2.1:5000".parse().unwrap(), true, s.ctx.clone()));
        let (reader, writer) = tokio::io::split(ours);
        let mut misty = Client { reader: LineReader::new(reader), writer, syncs: 0 };
        misty.send(&format!("PASS {token}")).await;
        misty.send("NICK misty").await;
        misty.send("USER misty 0 * :misty").await;
        let refused = closed(&mut misty).await;
        assert!(refused.iter().any(|l| l.ends_with(":You are banned from this server: spam links")), "{refused:#?}");
    }

    #[tokio::test]
    async fn kicks_over_irc_follow_the_apps_rules() {
        let s = server().await;
        let mut oak = connect_with(&s.ctx, "oak", &[ADMIN_ROLE]).await;
        let mut ash = connect_with(&s.ctx, "ash", &[]).await;
        oak.until(|l| l.contains("JOIN")).await;
        s.ctx.db.set_owner(Some("ash")).await.unwrap();
        let said = oak.ask("KICK #general ash :bye").await;
        assert!(said.iter().any(|l| l.ends_with(":ash owns this server, so they can't be kicked.")), "{said:#?}");
        let said = oak.ask("MODE #general +b ash").await;
        assert!(said.iter().any(|l| l.ends_with(":ash owns this server, so they can't be banned.")), "{said:#?}");
        ash.sync().await;

        s.ctx.db.set_owner(None).await.unwrap();
        oak.send("KICK #general ash :mind the \x02language\x02").await;
        oak.until(|l| l.contains("Kicked ash (ash).")).await;
        assert_eq!(closed(&mut ash).await.last().unwrap(), "ERROR :Closing Link: Kicked: mind the language");
        let _back = connect_with(&s.ctx, "ash", &[]).await;
    }

    #[tokio::test]
    async fn a_database_error_is_named_as_the_reason() {
        let s = server().await;
        let mut ash = connect_with(&s.ctx, "ash", &[]).await;
        ash.sync().await;
        s.ctx.db.pool.close().await;
        ash.send("PRIVMSG #general :hi").await;
        let last = closed(&mut ash).await.pop();
        assert_eq!(last.as_deref(), Some("ERROR :Closing Link: The server's database had a problem"));
    }

    #[tokio::test]
    async fn an_unban_over_irc_shows_in_the_app() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let meowth = banned(&s.ctx, "meowth", &[]).await;
        let mut oak = connect_with(&s.ctx, "oak", &[ADMIN_ROLE]).await;
        oak.ask(&format!("MODE #general -b *!*@{meowth}")).await;
        let heard = admin.received();
        assert!(heard.contains(&ServerMsg::BanLifted { uid: meowth.clone() }));
        assert!(heard.iter().any(|m| matches!(m, ServerMsg::MemberUpdated(m) if m.uid == meowth && !m.banned)));
    }

    /// Whoever sent it hears what becomes of it, and an approved one reaches everyone, even those who
    /// joined since and were shown what's around it.
    #[tokio::test]
    async fn a_held_message_from_irc_is_answered_and_arrives_once_approved() {
        let s = server().await;
        let general = general(&s.ctx);
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let words = fireside_proto::AdminAction::ChangeAutomodWords { add: vec!["bad".into()], remove: Vec::new() };
        admin.send(ClientMsg::Admin(words)).await;
        let (mut ash, _) = Client::connect(&s.ctx, "ash", "").await;
        ash.ask("PRIVMSG #general :before").await;
        ash.send("PRIVMSG #general :bad").await;
        ash.until(|l| l.contains("NOTICE") && l.contains("#general is waiting")).await;
        ash.ask("PRIVMSG #general :bad too").await;
        ash.ask("PRIVMSG #general :after").await;
        let (mut misty, welcome) = Client::connect(&s.ctx, "misty", "server-time").await;
        let shown = [welcome, misty.sync().await].concat();
        assert!(shown.iter().any(|l| l.ends_with(":before")) && shown.iter().any(|l| l.ends_with(":after")));
        assert!(!shown.iter().any(|l| l.contains(":bad")), "{shown:#?}");

        let held: Vec<i64> = admin
            .received()
            .iter()
            .filter_map(|m| if let ServerMsg::MessageHeld(h) = m { Some(h.message.id) } else { None })
            .collect();
        admin.send(ClientMsg::ReviewHeld { message: held[0], approve: true }).await;
        admin.send(ClientMsg::ReviewHeld { message: held[1], approve: false }).await;
        let got = misty.until(|l| l.contains("PRIVMSG #general :bad")).await;
        assert_eq!(got.iter().filter(|l| l.contains("PRIVMSG #general :bad")).count(), 1, "{got:#?}");
        // It's theirs, so like the rest of what they send it isn't echoed.
        let got = ash.until(|l| l.contains("was declined")).await;
        assert!(!got.iter().any(|l| l.contains("PRIVMSG")), "{got:#?}");
        assert!(got.iter().any(|l| l.contains("was approved")), "{got:#?}");
        let history = s.ctx.db.history(general).await.unwrap();
        assert_eq!(history.iter().map(|m| m.body.as_str()).collect::<Vec<_>>(), ["before", "bad", "after"]);
    }

    /// What's done from IRC is in the audit log as from the app. IRC itself doesn't show it.
    #[tokio::test]
    async fn the_audit_log_has_what_was_done_over_irc() {
        use fireside_proto::audit::{AuditEntry, AuditField, AuditKind};
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut oak = connect_with(&s.ctx, "oak", &[ADMIN_ROLE]).await;
        let mut ash = connect_with(&s.ctx, "ash", &[]).await;
        oak.until(|l| l.contains("JOIN")).await;
        admin.received();

        let mut lines = oak.ask("TOPIC #general :Be nice").await;
        // The same again changes nothing, and someone without the permission is refused.
        lines.extend(oak.ask("TOPIC #general :Be nice").await);
        ash.ask("TOPIC #general :mine").await;
        ash.ask("KICK #general oak :mine").await;
        oak.send("KICK #general ash :mind the language").await;
        lines.extend(oak.until(|l| l.contains("Kicked ash (ash).")).await);
        oak.send("MODE #general +b *!*@ash :spam").await;
        lines.extend(oak.until(|l| l.contains("Banned ash (ash).")).await);
        let meowth = banned(&s.ctx, "meowth", &[]).await;
        lines.extend(oak.ask(&format!("MODE #general -b *!*@{meowth}")).await);

        let entry = |m| if let ServerMsg::AuditLogged(entry) = m { Some(entry) } else { None };
        let logged: Vec<AuditEntry> = admin.received().into_iter().filter_map(entry).collect();
        let what: Vec<_> =
            logged.iter().map(|e| (e.kind, e.by.id.as_str(), e.target.id.as_str(), e.reason.as_str())).collect();
        let general = general(&s.ctx).to_string();
        assert_eq!(
            what,
            [
                (AuditKind::ChannelUpdated, "oak", general.as_str(), ""),
                (AuditKind::Kick, "oak", "ash", "mind the language"),
                (AuditKind::Ban, "oak", "ash", "spam"),
                (AuditKind::Unban, "oak", meowth.as_str(), ""),
            ]
        );
        let [topic] = logged[0].changes.as_slice() else { panic!("{:?}", logged[0]) };
        assert_eq!((topic.field, topic.old.as_str(), topic.new.as_str()), (AuditField::Topic, "", "Be nice"));
        assert!(!lines.iter().any(|l| l.to_lowercase().contains("audit")), "{lines:#?}");
    }

    /// A ban landing anywhere in someone's sign-in leaves them out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_ban_during_sign_in_leaves_nobody_connected() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        for i in 0..40u64 {
            let uid = format!("ash{i}");
            let token = password(&s.ctx, &uid).await;
            let (ours, theirs) = tokio::io::duplex(1 << 16);
            let session = tokio::spawn(run(theirs, "192.0.2.1:5000".parse().unwrap(), true, s.ctx.clone()));
            let (_reader, mut writer) = tokio::io::split(ours);
            writer.write_all(format!("PASS {token}\r\nNICK {uid}\r\nUSER {uid} 0 * :x\r\n").as_bytes()).await.unwrap();
            // From before it starts to well after it's done.
            tokio::time::sleep(Duration::from_micros(i * 250)).await;
            admin.send(ClientMsg::Admin(AdminAction::BanMember { uid: uid.clone(), reason: String::new() })).await;
            let _ = tokio::time::timeout(Duration::from_secs(10), session).await.expect("the session ended").unwrap();
            assert!(s.ctx.hub.sessions_of(&uid).is_empty() && is_banned(&s.ctx, &uid).await);
        }
    }

    #[tokio::test]
    async fn away_is_the_fireside_status() {
        let s = server().await;
        let (mut ash, _) = Client::connect(&s.ctx, "ash", "away-notify").await;
        let (mut misty, _) = Client::connect(&s.ctx, "misty", "away-notify").await;
        let presence = |uid: &str| s.ctx.hub.user_by_uid(uid).unwrap().presence;

        // AWAY with a message is Away, on every device and for next time.
        assert!(misty.ask("AWAY :lunch").await.iter().any(|l| l.contains(" 306 ")));
        assert_eq!(presence("misty"), Presence::Away);
        assert_eq!(s.ctx.db.presence("misty").await.unwrap(), Presence::Away);
        assert!(ash.until(|l| l.contains(" AWAY ")).await.contains(&":misty!fs@misty AWAY :Away".to_owned()));
        let who = ash.ask("WHO misty").await;
        assert!(who.iter().any(|l| l.contains(" 352 ") && l.contains(" misty G :0 misty")), "{who:#?}");
        let whois = ash.ask("WHOIS misty").await;
        assert!(whois.iter().any(|l| l.ends_with(" 301 ash misty :Away")), "{whois:#?}");
        assert!(ash.ask("USERHOST misty").await.iter().any(|l| l.ends_with(":misty=-fs@misty")));

        // Do Not Disturb, by name, and it survives a client's own away message.
        misty.ask("AWAY :Do Not Disturb").await;
        assert_eq!(presence("misty"), Presence::DoNotDisturb);
        assert!(ash.until(|l| l.contains(" AWAY ")).await.contains(&":misty!fs@misty AWAY :Do Not Disturb".to_owned()));
        misty.ask("AWAY :Auto away").await;
        assert_eq!(presence("misty"), Presence::DoNotDisturb);

        // AWAY alone is back to Online.
        assert!(misty.ask("AWAY").await.iter().any(|l| l.contains(" 305 ")));
        assert_eq!(presence("misty"), Presence::Online);
        assert!(ash.until(|l| l.contains(" AWAY")).await.contains(&":misty!fs@misty AWAY".to_owned()));
        let who = ash.ask("WHO misty").await;
        assert!(who.iter().any(|l| l.contains(" misty H :0 misty")), "{who:#?}");

        // Going invisible elsewhere, before this connection hears of it, sticks.
        s.ctx.db.set_presence("misty", Presence::Invisible).await.unwrap();
        misty.ask("AWAY :Auto away").await;
        assert_eq!(s.ctx.db.presence("misty").await.unwrap(), Presence::Invisible);
        s.ctx.db.set_presence("misty", Presence::Online).await.unwrap();

        // A status set in the app shows too, and so do all of someone's devices going idle.
        s.ctx.hub.update_identity("misty", |u| u.presence = Presence::DoNotDisturb);
        assert!(ash.until(|l| l.contains(" AWAY ")).await.contains(&":misty!fs@misty AWAY :Do Not Disturb".to_owned()));
        s.ctx.hub.update_identity("misty", |u| u.presence = Presence::Online);
        let session = s.ctx.hub.user_by_uid("misty").unwrap().session;
        s.ctx.hub.set_idle(session, true);
        assert!(ash.until(|l| l.contains(" AWAY :Idle")).await.contains(&":misty!fs@misty AWAY :Idle".to_owned()));

        // Someone arriving away is announced away right after they join.
        s.ctx.db.upsert_user("brock", &[0; 32], "brock", 8).await.unwrap();
        s.ctx.db.set_presence("brock", Presence::Away).await.unwrap();
        let (_brock, _) = Client::connect(&s.ctx, "brock", "").await;
        let lines = ash.until(|l| l.contains("brock!fs@brock AWAY")).await;
        let join = lines.iter().position(|l| l.starts_with(":brock!fs@brock JOIN")).expect("joined");
        let away = lines.iter().position(|l| l == ":brock!fs@brock AWAY :Away").expect("away");
        assert!(join < away, "{lines:#?}");
    }

    /// A server mute is the person's, however they connect: signing in over IRC again, with no
    /// other device connected, doesn't lift it for the app.
    #[tokio::test]
    async fn a_server_mute_survives_reconnecting_over_irc() {
        let s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let (mut ash, _) = Client::connect(&s.ctx, "ash", "").await;
        let session = s.ctx.hub.user_by_uid("ash").unwrap().session;
        admin
            .send(ClientMsg::Admin(AdminAction::SetUserVoice { session, server_mute: true, server_deaf: false }))
            .await;
        assert!(s.ctx.hub.user(session).unwrap().voice.server_mute);

        // Their only connection closes: the server has let go of it once the stream ends.
        ash.send("QUIT").await;
        while let Ok(Some(_)) = ash.reader.next_line().await {}
        assert!(s.ctx.hub.user_by_uid("ash").is_none());

        let (_ash, _) = Client::connect(&s.ctx, "ash", "").await;
        let back = s.ctx.hub.user_by_uid("ash").unwrap();
        assert_ne!(back.session, session);
        assert!(back.voice.server_mute && !back.voice.server_deaf);
        // So the app, connecting next, is muted too.
        let _app = Device::connect(&s.ctx, "ash", false).await;
        let theirs: Vec<bool> =
            s.ctx.hub.users().iter().filter(|u| u.uid == "ash").map(|u| u.voice.server_mute).collect();
        assert_eq!(theirs, [true, true]);
    }

    #[tokio::test]
    async fn invisible_people_are_left_out() {
        let s = server().await;
        let (mut ash, _) = Client::connect(&s.ctx, "ash", "").await;
        let (mut misty, _) = Client::connect(&s.ctx, "misty", "").await;
        ash.until(|l| l.contains("misty!fs@misty JOIN")).await;

        // Going invisible in the app reads as leaving.
        s.ctx.db.set_presence("misty", Presence::Invisible).await.unwrap();
        s.ctx.hub.update_identity("misty", |u| u.presence = Presence::Invisible);
        assert!(
            ash.until(|l| l.contains(" QUIT ")).await.contains(&":misty!fs@misty QUIT :Left the server".to_owned())
        );
        let names = ash.ask("NAMES #general").await;
        assert!(!names.iter().any(|l| l.contains("misty")), "{names:#?}");
        let who = ash.ask("WHO *").await;
        assert!(!who.iter().any(|l| l.contains("misty")), "{who:#?}");
        assert!(ash.ask("WHOIS misty").await.iter().any(|l| l.contains(" 401 ")));
        assert_eq!(ash.ask("ISON misty").await, [":fireside.local 303 ash :"]);
        // Even in a voice channel: IRC has no voice to show them in.
        let session = s.ctx.hub.user_by_uid("misty").unwrap().session;
        s.ctx.hub.update(session, |u| u.voice_channel = Some(99));
        assert!(!ash.sync().await.iter().any(|l| l.contains("misty")));
        s.ctx.hub.update(session, |u| u.voice_channel = None);

        // Nor does someone connecting now see them.
        let (_brock, welcome) = Client::connect(&s.ctx, "brock", "").await;
        assert!(!welcome.iter().any(|l| l.contains("misty")), "{welcome:#?}");

        // They still see themselves, and IRC's AWAY doesn't make them visible.
        assert!(misty.ask("WHOIS misty").await.iter().any(|l| l.contains(" 311 ")));
        let away = misty.ask("AWAY :brb").await;
        assert!(away.iter().any(|l| l.contains(" 306 ")) && away.iter().any(|l| l.contains("invisible")));
        assert_eq!(s.ctx.hub.user_by_uid("misty").unwrap().presence, Presence::Invisible);

        // Coming back reads as joining.
        s.ctx.hub.update_identity("misty", |u| u.presence = Presence::Online);
        ash.until(|l| l.contains("misty!fs@misty JOIN #general")).await;
        assert!(ash.ask("NAMES #general").await.iter().any(|l| l.contains("misty")));
    }

    #[tokio::test]
    async fn a_nickname_is_given_up_before_someone_takes_it() {
        let s = server().await;
        let (_ash, _) = Client::connect(&s.ctx, "ash", "").await;
        let (_misty, _) = Client::connect(&s.ctx, "misty", "").await;
        let (_brock, _) = Client::connect(&s.ctx, "brock", "").await;
        let (mut oak, _) = Client::connect(&s.ctx, "oak", "").await;
        let rename = |uid: &str, nickname: &str| {
            s.ctx.hub.update_identity(uid, |u| u.nickname = nickname.to_owned());
        };
        let changes = |lines: Vec<String>| -> Vec<String> {
            lines.into_iter().filter(|l| l.contains(" NICK ") || l.contains(" JOIN #general")).collect()
        };
        rename("brock", "misty|mist");
        oak.until(|l| l.contains(":brock!fs@brock NICK ")).await;

        // Ash was here first, so misty makes way, and brock for misty.
        rename("ash", "misty");
        assert_eq!(
            changes(oak.until(|l| l.contains(":ash!fs@ash NICK ")).await),
            [
                ":misty|mist!fs@brock NICK :misty|mist|broc",
                ":misty!fs@misty NICK :misty|mist",
                ":ash!fs@ash NICK :misty",
            ]
        );

        // The same when ash arrives with the name.
        s.ctx.hub.update_identity("ash", |u| u.presence = Presence::Invisible);
        oak.until(|l| l.contains("!fs@ash QUIT ")).await;
        s.ctx.hub.update_identity("ash", |u| u.presence = Presence::Online);
        assert_eq!(
            changes(oak.until(|l| l.contains("!fs@ash JOIN #general")).await),
            [
                ":misty|mist!fs@brock NICK :misty|mist|broc",
                ":misty!fs@misty NICK :misty|mist",
                ":misty!fs@ash JOIN #general",
            ]
        );

        // Ash and misty trade names.
        rename("ash", "misty|mist");
        assert_eq!(
            changes(oak.until(|l| l.contains("!fs@ash NICK ")).await),
            [":misty!fs@ash NICK :_ash", ":misty|mist!fs@misty NICK :misty", ":_ash!fs@ash NICK :misty|mist"]
        );
    }

    #[tokio::test]
    async fn the_chats_of_voice_channels_are_left_out() {
        let s = server().await;
        let lounge = s.ctx.channels().iter().find(|c| c.name == "Lounge").unwrap().id;
        let mut app = Device::connect(&s.ctx, "misty", false).await;
        let mut phone = Device::connect(&s.ctx, "ash", false).await;
        let (mut c, welcome) = Client::connect(&s.ctx, "ash", CAPS).await;
        assert!(welcome.iter().any(|l| l.contains("voice channels and their chats")), "{welcome:#?}");
        c.sync().await;

        // Even what names them, and what their app reads there.
        let say = |body: &str, pings: &[&str]| ClientMsg::SendText {
            channel: lounge,
            body: body.into(),
            pings: pings.iter().map(|p| (*p).to_owned()).collect(),
            role_pings: Vec::new(),
            reply_to: None,
            attachments: Vec::new(),
        };
        app.send(ClientMsg::Typing { channel: lounge }).await;
        app.send(say("ash, over here", &["ash"])).await;
        let id = s.ctx.db.history(lounge).await.unwrap()[0].id;
        app.send(ClientMsg::EditMessage {
            channel: lounge,
            message: id,
            body: "ash, here".into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
        })
        .await;
        app.send(ClientMsg::React { channel: lounge, message: id, emoji: "👍".into(), add: true }).await;
        phone.send(ClientMsg::MarkRead { channels: vec![(lounge, id)] }).await;
        app.send(ClientMsg::DeleteMessage { channel: lounge, message: id }).await;
        app.send(say("still here", &[])).await;
        assert_eq!(c.sync().await, Vec::<String>::new());

        // Nor do they get in by asking.
        for line in
            ["LIST", "CHATHISTORY TARGETS timestamp=2000-01-01T00:00:00.000Z timestamp=2999-01-01T00:00:00.000Z 50"]
        {
            let got = c.ask(line).await;
            assert!(!got.iter().any(|l| l.to_lowercase().contains("lounge")), "{got:#?}");
        }
        c.ask("JOIN #lounge").await;
        c.ask("PRIVMSG #lounge :hello").await;
        assert_eq!(s.ctx.db.history(lounge).await.unwrap().len(), 1);
    }

    /// Every command there is, and whether it takes part. Those that do are refused while timed out
    /// before anything comes of them, each in its own terms.
    #[tokio::test]
    async fn someone_timed_out_can_read_but_not_take_part() {
        let s = server().await;
        let general = general(&s.ctx);
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let (mut ash, _) = Client::connect(&s.ctx, "ash", "message-tags draft/message-edit echo-message").await;
        ash.send("PRIVMSG #general :before").await;
        ash.until(|l| l.contains("before")).await;
        let id = s.ctx.db.history(general).await.unwrap()[0].id;
        let time_out =
            AdminAction::TimeOut { uid: "ash".into(), secs: 7200, reason: "mind the \x02language\x02 @admin".into() };
        admin.send(ClientMsg::Admin(time_out)).await;
        let told = ash.until(|l| l.contains("NOTICE")).await;
        let notice = "You're timed out on this server for 2 hours. You can read and listen, but not take part. \
                      Reason: mind the language @admin";
        assert!(told.iter().any(|l| l.ends_with(notice)), "{told:#?}");

        admin.received();
        let why = "You're timed out for another 2 hours, so you can't do that.";
        for (line, answer) in [
            ("PRIVMSG #general :hi".to_owned(), " 404 "),
            ("PRIVMSG #general :\u{1}ACTION waves\u{1}".into(), " 404 "),
            ("NOTICE #general :hi".into(), " NOTICE "),
            (format!("@+draft/react=x;+draft/reply={id} TAGMSG #general"), " NOTICE "),
            (format!("@+draft/unreact=x;+draft/reply={id} TAGMSG #general"), " NOTICE "),
            (format!("@draft/target-msgid={id} EDIT #general :changed"), " FAIL EDIT "),
            ("TOPIC #general :mine now".into(), " 482 "),
            ("MODE #general +b *!*@admin".into(), " 482 "),
            ("MODE #general b".into(), " 482 "),
            ("KICK #general admin :bye".into(), " 482 "),
            ("TIMEOUT ash off".into(), " NOTICE "),
            ("NICK loud".into(), " NOTICE "),
            ("SETNAME :loud".into(), " NOTICE "),
        ] {
            let got = ash.ask(&line).await;
            assert!(got.len() == 1 && got[0].contains(answer) && got[0].ends_with(why), "{line}: {got:#?}");
        }
        assert_eq!(admin.received(), [], "nobody else notices");
        assert_eq!(s.ctx.db.history(general).await.unwrap()[0].body, "before");
        assert_eq!(s.ctx.db.known_user("ash").await.unwrap().unwrap().nickname, "ash");

        let (pings, role_pings, attachments) = (Vec::new(), Vec::new(), Vec::new());
        let body = "read this".to_owned();
        admin
            .send(ClientMsg::SendText { channel: general, body, pings, role_pings, reply_to: None, attachments })
            .await;
        assert!(ash.until(|l| l.contains("read this")).await.iter().any(|l| l.contains("PRIVMSG #general")));
        for line in
            ["TOPIC #general", "MODE #general", "NAMES #general", "WHO #general", "LIST", "WHOIS admin", "AWAY :lunch"]
        {
            let got = ash.ask(line).await;
            assert!(!got.is_empty() && !got.iter().any(|l| l.contains("timed out")), "{line}: {got:#?}");
        }
        // In again, they're told first thing: with the welcome, or right after it.
        let (mut again, welcome) = Client::connect(&s.ctx, "ash", "").await;
        let told = |l: &str| l.contains("You're timed out on this server for 2 hours");
        if !welcome.iter().any(|l| told(l)) {
            again.until(told).await;
        }

        admin.send(ClientMsg::Admin(AdminAction::LiftTimeout { uid: "ash".into() })).await;
        ash.until(|l| l.ends_with(timeouts::OVER)).await;
        ash.send("PRIVMSG #general :after").await;
        ash.until(|l| l.contains("after")).await;
    }

    #[tokio::test]
    async fn timeouts_are_given_and_ended_over_irc() {
        let s = server().await;
        let mods = s.ctx.db.create_role("mods", None, Permissions::TIMEOUT_MEMBERS, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        s.ctx.db.upsert_user("oak", &[0; 32], "oak", 8).await.unwrap();
        s.ctx.db.set_member_role("oak", mods, true).await.unwrap();
        let (mut oak, _) = Client::connect(&s.ctx, "oak", "").await;
        let (mut ash, _) = Client::connect(&s.ctx, "ash", "").await;
        Device::connect(&s.ctx, "gone", false).await.disconnect();
        oak.sync().await;
        let log = crate::conn::tests::Logged::default();
        let _listening = log.listen();
        for (line, answer) in [
            ("TIMEOUT ash", "Not enough parameters"),
            ("TIMEOUT nobody 2h", "No such nick"),
            ("TIMEOUT ash soon", "isn't a length"),
            ("TIMEOUT ash 5w", "A timeout lasts between"),
            ("TIMEOUT ash off", "ash isn't timed out."),
            ("TIMEOUT oak 2h", "You can't time yourself out."),
            ("TIMEOUT ash 1h30m :mind the \x02language\x02", "Timed out ash (ash) for 1 hour 30 minutes."),
            // Not connected, by UID.
            ("timeout *!*@gone 2d", "Timed out gone (gone) for 2 days."),
        ] {
            let got = oak.ask(line).await;
            assert!(got.iter().any(|l| l.contains(answer)), "{line}: {got:#?}");
        }
        // Only what was done, not what there was nothing to do about.
        let logged = log.take().iter().filter(|l| l.contains("timeout over IRC")).count();
        assert_eq!(logged, 2);
        let told = ash.until(|l| l.contains("timed out")).await;
        assert!(told.iter().any(|l| l.ends_with("Reason: mind the language")), "{told:#?}");
        assert!(s.ctx.timeouts.is("gone"));
        assert!(oak.ask("TIMEOUT ash off").await.iter().any(|l| l.ends_with("ash (ash) can take part again.")));
        assert!(ash.ask("TIMEOUT oak 2h").await.iter().any(|l| l.contains("You need the Time out members permission")));
        assert!(!s.ctx.timeouts.is("ash") && !s.ctx.timeouts.is("oak"));
    }
}

/// Mentions sent from IRC.
#[cfg(test)]
mod ping_tests {
    use super::*;

    fn user(session: SessionId, uid: &str, nickname: &str) -> UserInfo {
        UserInfo {
            session,
            uid: uid.into(),
            nickname: nickname.into(),
            avatar: None,
            roles: Vec::new(),
            first_seen: 0,
            voice_channel: None,
            voice: VoiceState::default(),
            security_level: 8,
            profile: fireside_proto::UserProfile::default(),
            public_key: [0; 32],
            presence: Default::default(),
            idle: false,
            entry_sound: None,
        }
    }

    #[tokio::test]
    async fn irc_nicknames_ping_the_person_they_name() {
        let s = crate::conn::tests::server().await;
        let (stream, _other_end) = tokio::io::duplex(64);
        let (reader, writer) = tokio::io::split(stream);
        let mut irc = Irc::new(s.ctx.clone(), ([127, 0, 0, 1], 1).into(), true, LineReader::new(reader), writer);
        irc.session = 1;
        irc.uid = "me".into();
        let users =
            [user(1, "me", "Me"), user(2, "ash", "Ash Ketchum"), user(3, "alex1", "Alex"), user(4, "alex2", "Alex")];
        irc.users = users.into_iter().map(|u| (u.session, u)).collect();
        irc.nicks = irc.assign_nicks();
        let (ash, alex2) = (irc.nicks["ash"].clone(), irc.nicks["alex2"].clone());
        assert_ne!(ash, "Ash Ketchum");

        // An IRC nickname pings its person, and reads as their Fireside name in the app.
        let (body, pings, _) = irc.pings(&format!("{ash}: hi, and @{alex2} too"));
        assert_eq!(body, "Ash Ketchum: hi, and @Alex too");
        assert_eq!(pings, ["ash", "alex2"]);
        // A Fireside name two people share means whoever holds it as an IRC nickname, as IRC
        // shows it; the longest name wins over a shorter one.
        let alex = irc.uid_by_nick("Alex").unwrap();
        assert_eq!(irc.pings("@Alex hi").1, [alex]);
        assert_eq!(irc.pings("@Ash Ketchum hi").1, ["ash"]);

        // Swapping in a nickname never adds an `@everyone` that wasn't typed.
        let loud = user(5, "loud", "Loud @everyone");
        irc.users.insert(loud.session, loud);
        irc.nicks = irc.assign_nicks();
        let nick = irc.nicks["loud"].clone();
        assert_eq!(irc.pings(&format!("{nick}: hi")).0, format!("{nick}: hi"));
    }
}

/// The queue's bound in bytes, which a few big messages reach long before [`MAX_SENDQ`].
#[cfg(test)]
mod sendq_tests {
    use super::*;

    #[tokio::test]
    async fn a_queue_past_its_byte_bound_ends_the_session() {
        let s = crate::conn::tests::server().await;
        // Nobody reads the other end.
        let (stream, _other_end) = tokio::io::duplex(64);
        let (reader, writer) = tokio::io::split(stream);
        let mut irc = Irc::new(s.ctx.clone(), ([127, 0, 0, 1], 1).into(), true, LineReader::new(reader), writer);
        let (tx, mut rx) = outbox::channel();
        let big = ServerMsg::Image { hash: [0; 32], bytes: vec![0; fireside_proto::MAX_IMAGE_BYTES] };
        while tx.send(big.clone()).is_ok() {}
        assert!(rx.len() < MAX_SENDQ && rx.has_overflowed());

        let ended = tokio::time::timeout(Duration::from_secs(10), irc.serve(&mut rx)).await.expect("the session ends");
        // Whichever notices first: the watch on the queue, or the next event taken from it.
        match ended {
            Err(e) => assert_eq!(e.to_string(), "SendQ exceeded"),
            Ok(()) => assert!(irc.out.contains("SendQ exceeded"), "{}", irc.out),
        }
    }
}
