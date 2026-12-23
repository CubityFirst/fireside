//! End-to-end check of timeouts and what the audit log says of them, against a server it starts itself on
//! free ports of this machine. Takes a bit over a minute, since that's the shortest timeout:
//!
//! ```text
//! cargo run -p fireside-core --example timeouts -- <fireside-server binary> <empty scratch dir>
//! ```
//!
//! Misty is the administrator. Ash is on two devices (one in voice, sharing) and on IRC, has a
//! webhook, and may read the audit log. With a server from before [`timeouts::SINCE`] it only checks
//! that kicking still works there: the app doesn't offer timeouts.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::dm::{DmCommand, DmEvent};
use fireside_core::{Command, CoreHandle, Event, ServerEvent};
use fireside_proto::audit::{AuditEntry, AuditField, AuditFilter, AuditKind};
use fireside_proto::integration::IntegrationAction;
use fireside_proto::timeouts::{self, OwnTimeout};
use fireside_proto::video::{SCREEN_STREAM, ShareRequest, ShareSource};
use fireside_proto::{AdminAction, ChannelId, ChannelKind, ClientMsg, Permissions, ServerMsg, SessionId, UserInfo};

mod support;
use support::Server;

/// One on free ports, with a site for webhooks.
fn start(binary: &str, dir: &Path) -> anyhow::Result<(Server, u16)> {
    let port = UdpSocket::bind("127.0.0.1:0")?.local_addr()?.port();
    let free = || anyhow::Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port());
    let (irc, tls, site) = (free()?, free()?, free()?);
    let mut config = support::config_for("Timeouts", port, irc, tls);
    config += &format!("\n[web]\nenabled = true\ndomain = \"localhost\"\nhttp_bind = \"127.0.0.1:{site}\"\n");
    let mut server = Server::with_config(Path::new(binary), dir, irc, &config)?;
    server.start()?;
    Ok((server, port))
}

/// POSTs a message to a webhook on this machine, and returns the status.
fn post(url: &str) -> anyhow::Result<u16> {
    let (host, path) = url.strip_prefix("http://").and_then(|u| u.split_once('/')).context("not a local URL")?;
    let port = host.rsplit(':').next().unwrap_or_default().parse()?;
    let mut tcp = TcpStream::connect(("127.0.0.1", port))?;
    tcp.set_read_timeout(Some(Duration::from_secs(10)))?;
    let body = r#"{"text":"build 41 passed"}"#;
    let head = "Host: localhost\r\nConnection: close\r\nContent-Type: application/json";
    let length = body.len();
    tcp.write_all(format!("POST /{path} HTTP/1.1\r\n{head}\r\nContent-Length: {length}\r\n\r\n{body}").as_bytes())?;
    let mut status = String::new();
    BufReader::new(tcp).read_line(&mut status)?;
    status.split(' ').nth(1).context("no status")?.parse().context("not a status")
}

struct Client {
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    uid: String,
    session: SessionId,
    version: u32,
    voice: Option<ChannelId>,
    text: Option<ChannelId>,
}

impl Client {
    /// Signs in as whoever `dir` holds.
    fn connect(name: &str, dir: &Path, port: u16, key: Option<&str>) -> anyhow::Result<Self> {
        let (core, rx, uid) = support::client(name, dir)?;
        core.send(Command::Connect {
            server: 1,
            address: format!("127.0.0.1:{port}"),
            fingerprint: None,
            privilege_key: key.map(str::to_owned),
        });
        loop {
            match rx.recv_timeout(Duration::from_secs(15)).context("no welcome")? {
                Event::Server { event: ServerEvent::Connected { session, version, channels, .. }, .. } => {
                    let voice = channels.iter().find(|c| c.kind == ChannelKind::Voice).map(|c| c.id);
                    let text = channels.iter().find(|c| c.kind == ChannelKind::Text).map(|c| c.id);
                    return Ok(Self { core, rx, uid, session, version, voice, text });
                }
                Event::Server { event: ServerEvent::Rejected(r), .. } => bail!("{name} was refused: {r}"),
                _ => {}
            }
        }
    }

    fn send(&self, msg: ClientMsg) {
        self.core.send(Command::Send { server: 1, msg });
    }

    fn admin(&self, action: AdminAction) {
        self.send(ClientMsg::Admin(action));
    }

    fn say(&self, body: &str) {
        let (pings, role_pings, attachments) = (Vec::new(), Vec::new(), Vec::new());
        let channel = self.text.unwrap_or_default();
        self.send(ClientMsg::SendText { channel, body: body.into(), pings, role_pings, reply_to: None, attachments });
    }

    /// The first event `pick` accepts, waiting up to `wait`. Earlier ones are dropped.
    fn event<T>(&self, what: &str, wait: u64, mut pick: impl FnMut(&Event) -> Option<T>) -> anyhow::Result<T> {
        let end = Instant::now() + Duration::from_secs(wait);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let event = self.rx.recv_timeout(left).with_context(|| format!("never heard: {what}"))?;
            if let Some(found) = pick(&event) {
                return Ok(found);
            }
        }
    }

    fn next<T>(&self, what: &str, mut pick: impl FnMut(&ServerMsg) -> Option<T>) -> anyhow::Result<T> {
        self.event(what, 10, |e| match e {
            Event::Server { event: ServerEvent::Message(msg), .. } => pick(msg),
            _ => None,
        })
    }

    fn timed_out(&self) -> anyhow::Result<Option<OwnTimeout>> {
        self.next("word of their timeout", |m| match m {
            ServerMsg::TimedOut(t) => Some(t.clone()),
            _ => None,
        })
    }

    fn refusal(&self) -> anyhow::Result<String> {
        self.next("a refusal", |m| match m {
            ServerMsg::Error { message } => Some(message.clone()),
            _ => None,
        })
    }

    /// Why the server ended a stream of theirs, or didn't let it start.
    fn stopped(&self) -> anyhow::Result<String> {
        self.next("the end of the share", |m| match m {
            ServerMsg::VideoStopped { reason, .. } => Some(reason.clone()),
            _ => None,
        })
    }

    /// The next message in a channel.
    fn text(&self) -> anyhow::Result<String> {
        self.next("a message", |m| match m {
            ServerMsg::Text(t) => Some(t.body.clone()),
            _ => None,
        })
    }

    fn user(&self, what: &str, pick: impl Fn(&UserInfo) -> bool) -> anyhow::Result<()> {
        self.next(what, |m| matches!(m, ServerMsg::UserUpdated(u) if pick(u)).then_some(()))
    }

    /// The next entry of the audit log it's told of as it happens.
    fn logged(&self) -> anyhow::Result<AuditEntry> {
        self.next("an entry", |m| if let ServerMsg::AuditLogged(e) = m { Some(e.clone()) } else { None })
    }

    /// The audit log's kicks, bans and timeouts, newest first.
    fn log(&self) -> anyhow::Result<Vec<AuditEntry>> {
        self.send(ClientMsg::FetchAuditLog { before: None, filter: AuditFilter::Members });
        self.next("the audit log", |m| match m {
            ServerMsg::AuditLog { entries, .. } => Some(entries.clone()),
            _ => None,
        })
    }
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [binary, dir] = args.as_slice() else { bail!("usage: timeouts <fireside-server> <empty scratch dir>") };
    let dir = Path::new(dir);
    let (mut server, port) = start(binary, dir)?;
    let connect = |name: &str, key: Option<&str>| Client::connect(name, &dir.join(name), port, key);

    let key = server.admin_key()?;
    let misty = connect("misty", Some(&key))?;
    let pc = connect("ash", None)?;
    // The same person on another device.
    std::fs::create_dir_all(dir.join("ash-phone"))?;
    for entry in std::fs::read_dir(dir.join("ash"))? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            std::fs::copy(entry.path(), dir.join("ash-phone").join(entry.file_name()))?;
        }
    }
    let phone = connect("ash-phone", None)?;
    let ash = pc.uid.clone();
    ensure!(ash == phone.uid && pc.session != phone.session);

    if misty.version < timeouts::SINCE {
        println!("server speaks v{}: no timeouts, and the rest goes on", misty.version);
        pc.say("hello from a newer app");
        ensure!(misty.text()? == "hello from a newer app");
        misty.admin(AdminAction::Kick { session: pc.session, reason: "calm down".into() });
        let kicked = |m: &ServerMsg| matches!(m, ServerMsg::Kicked { banned: false, .. }).then_some(());
        pc.next("being kicked", kicked)?;
        phone.next("being kicked", kicked)?;
        println!("all good");
        return Ok(());
    }

    // Somewhere for Ash's webhook to come from, and something to keep from Ash meanwhile.
    let role = AdminAction::CreateRole {
        name: "Hooks".into(),
        color: None,
        permissions: Permissions::MANAGE_WEBHOOKS | Permissions::KICK_MEMBERS | Permissions::VIEW_AUDIT_LOG,
        hoist: false,
        mentionable: false,
    };
    misty.admin(role);
    let role = misty.next("the new role", |m| match m {
        ServerMsg::RolesUpdated(roles) => roles.iter().find(|r| r.name == "Hooks").map(|r| r.id),
        _ => None,
    })?;
    misty.admin(AdminAction::SetMemberRole { uid: ash.clone(), role, granted: true });
    pc.user("the role", |u| u.roles.contains(&role))?;
    let channel = pc.text.context("no text channel")?;
    let action = IntegrationAction::CreateWebhook { channel, name: "Build alerts".into(), avatar: None };
    pc.admin(AdminAction::Integration { id: 1, action });
    let url = pc.next("the webhook", |m| match m {
        ServerMsg::IntegrationDone { secret, .. } => Some(secret.clone().map(|(_, secret)| secret.0)),
        _ => None,
    })?;
    let url = url.context("no webhook was made")?;
    ensure!(post(&url)? == 200);

    // It waits for a moderator, and goes on waiting while they're timed out.
    misty.admin(AdminAction::ChangeAutomodWords { add: vec!["giveaway".into()], remove: Vec::new() });
    misty.next("the list", |m| matches!(m, ServerMsg::AutomodWords(list) if list.len() == 1).then_some(()))?;
    pc.say("free giveaway");
    let held = |m: &ServerMsg| if let ServerMsg::MessageHeld(h) = m { Some(h.message.id) } else { None };
    let held = misty.next("a held message", held)?;

    println!("a timeout reaches every device, voice, the share, IRC and their webhook");
    let mut irc = server.irc(&ash, "")?;
    irc.until(" 001 ")?;
    irc.line("JOIN #general")?;
    irc.until(" 366 ")?;
    pc.send(ClientMsg::JoinVoice { channel: pc.voice.context("no voice channel")? });
    let request = ShareRequest { source: ShareSource::Screen, width: 640, height: 360, fps: 5, sound: true, av1: true };
    pc.send(ClientMsg::StartVideo { stream: SCREEN_STREAM, request });
    let streams = |count: usize| {
        move |m: &ServerMsg| matches!(m, ServerMsg::VideoStreams(list) if list.len() == count).then_some(())
    };
    misty.next("the share, with sound", |m| match m {
        ServerMsg::VideoStreams(list) => (list.len() == 1 && list[0].sound).then_some(()),
        _ => None,
    })?;
    let time_out = |secs: u32, reason: &str| AdminAction::TimeOut { uid: ash.clone(), secs, reason: reason.into() };
    misty.admin(time_out(3600, "calm <@everyone> **down**"));
    for device in [&pc, &phone] {
        let own = device.timed_out()?.context("told it's over")?;
        ensure!(own.reason == "calm <@everyone> **down**" && (3590..=3600).contains(&own.left_secs), "{own:?}");
    }
    let why = pc.stopped()?;
    ensure!(why == "you were timed out", "{why}");
    misty.next("the end of the share", streams(0))?;
    let told = irc.until("timed out")?;
    ensure!(told.contains("1 hour") && told.ends_with("calm <@everyone> **down**"), "{told}");
    ensure!(post(&url)? == 403, "the webhook still posts");

    println!("none of them can take part, and all of them can read");
    for device in [&pc, &phone] {
        device.say("sneaky");
        ensure!(device.refusal()?.starts_with("You're timed out for another"));
        device.send(ClientMsg::StartVideo { stream: SCREEN_STREAM, request });
        ensure!(device.stopped()?.starts_with("You're timed out for another"));
        device.admin(AdminAction::Kick { session: misty.session, reason: String::new() });
        ensure!(device.refusal()?.starts_with("You're timed out for another"));
        device.admin(AdminAction::LiftTimeout { uid: ash.clone() });
        ensure!(device.refusal()?.starts_with("You're timed out for another"));
        device.send(ClientMsg::ReviewHeld { message: held, approve: false });
        ensure!(device.refusal()?.starts_with("You're timed out for another"));
        device.send(ClientMsg::FetchAuditLog { before: None, filter: AuditFilter::All });
        ensure!(device.refusal()?.starts_with("You're timed out for another"));
    }
    irc.line("PRIVMSG #general :sneaky")?;
    irc.until("You're timed out for another")?;
    misty.say("over here");
    // The first message anyone hears, so nothing of theirs got through.
    ensure!(misty.text()? == "over here");
    ensure!(pc.text()? == "over here" && phone.text()? == "over here");
    irc.until("over here")?;
    phone.send(ClientMsg::FetchHistory { channel });
    phone.next("the channel's messages", |m| matches!(m, ServerMsg::History { .. }).then_some(()))?;

    println!("what was waiting before may still go in");
    misty.send(ClientMsg::ReviewHeld { message: held, approve: true });
    ensure!(misty.text()? == "free giveaway" && phone.text()? == "free giveaway");

    println!("direct messages go on");
    phone.core.send(Command::Dm(DmCommand::Open { server: 1, uid: misty.uid.clone() }));
    phone.event("the conversation", 10, |e| matches!(e, Event::Dm(DmEvent::Opened(_))).then_some(()))?;
    phone.core.send(Command::Dm(DmCommand::Send { peer: misty.uid.clone(), body: "sorry".into(), reply: None }));
    misty.event("a direct message", 10, |e| match e {
        Event::Dm(DmEvent::Conversation(c)) => c.messages.iter().any(|m| m.body == "sorry").then_some(()),
        _ => None,
    })?;

    println!("one ended early lets them back in everywhere");
    misty.admin(AdminAction::LiftTimeout { uid: ash.clone() });
    ensure!(pc.timed_out()?.is_none() && phone.timed_out()?.is_none());
    irc.until("take part again")?;
    phone.say("thanks");
    ensure!(misty.text()? == "thanks");
    // Those who may read the log hear of the next entry as it happens, Ash again too.
    misty.admin(time_out(120, ""));
    let started = misty.logged()?;
    ensure!((started.kind, started.target.id.as_str()) == (AuditKind::TimedOut, ash.as_str()), "{started:?}");
    ensure!(pc.timed_out()?.is_some() && phone.timed_out()?.is_some());
    misty.admin(AdminAction::LiftTimeout { uid: ash.clone() });
    for device in [&misty, &pc] {
        let lifted = device.logged()?;
        ensure!((lifted.kind, lifted.by.id.as_str()) == (AuditKind::TimeoutLifted, misty.uid.as_str()), "{lifted:?}");
    }
    ensure!(phone.timed_out()?.is_none());
    irc.line("PRIVMSG #general :really")?;
    ensure!(misty.text()? == "really");
    ensure!(post(&url)? == 200);
    ensure!(misty.text()? == "build 41 passed");

    println!("over IRC, and by the host, who a running server notices");
    let mut mod_irc = server.irc(&misty.uid, "")?;
    mod_irc.until(" 001 ")?;
    mod_irc.line(&format!("TIMEOUT *!*@{ash} 2h :over IRC"))?;
    ensure!(pc.timed_out()?.context("told it's over")?.reason == "over IRC");
    server.command(&["timeout", "lift", &ash])?;
    ensure!(pc.timed_out()?.is_none());
    let lifted = misty.next("what the host did", |m| match m {
        ServerMsg::AuditLogged(e) if e.kind == AuditKind::TimeoutLifted => Some(e.clone()),
        _ => None,
    })?;
    ensure!(lifted.by.id.is_empty() && lifted.by.name == "The server's host", "{lifted:?}");
    // It starts at some point while the host's command runs.
    let before = Instant::now();
    server.command(&["timeout", "set", &ash, "1m", "--reason", "from the host"])?;
    let after = Instant::now();
    let own = pc.timed_out()?.context("told it's over")?;
    ensure!(own.reason == "from the host" && own.left_secs <= 60, "{own:?}");
    ensure!(server.command(&["timeout", "list"])?.contains("from the host"));

    println!("it outlasts a kick and a restart, for new devices too, and ends by itself");
    misty.admin(AdminAction::Kick { session: pc.session, reason: "and out".into() });
    pc.next("being kicked", |m| matches!(m, ServerMsg::Kicked { .. }).then_some(()))?;
    server.stop();
    server.start()?;
    let connect = |name: &str| Client::connect(name, &dir.join(name), port, None);
    let (misty, pc) = (connect("misty")?, connect("ash")?);
    let own = pc.timed_out()?.context("told it's over")?;
    ensure!(own.reason == "from the host" && own.left_secs < 60, "{own:?}");
    pc.say("sneaky");
    ensure!(pc.refusal()?.starts_with("You're timed out for another"));
    ensure!(post(&url)? == 403, "the webhook posts after a restart");
    pc.event("the end of it", 60, |e| match e {
        Event::Server { event: ServerEvent::Message(ServerMsg::TimedOut(None)), .. } => Some(()),
        _ => None,
    })?;
    let (most, least) = (before.elapsed().as_secs(), after.elapsed().as_secs());
    ensure!(most >= 58 && least <= 70, "it took between {least} and {most} s");
    pc.say("back again");
    ensure!(misty.text()? == "back again");

    println!("the audit log has all of it, for those who may read it");
    let entries = misty.log()?;
    let seen: Vec<_> = entries.iter().map(|e| (e.kind, e.by.name.as_str())).collect();
    use AuditKind::{Kick, TimedOut, TimeoutEnded, TimeoutLifted};
    let host = "The server's host";
    let want = [
        (TimeoutEnded, "The server"),
        (Kick, "misty"),
        (TimedOut, host),
        (TimeoutLifted, host),
        (TimedOut, "misty"),
        (TimeoutLifted, "misty"),
        (TimedOut, "misty"),
        (TimeoutLifted, "misty"),
        (TimedOut, "misty"),
    ];
    ensure!(seen == want, "{seen:?}");
    ensure!(entries.iter().all(|e| e.target.id == ash) && entries[8].reason == "calm <@everyone> **down**");
    let long =
        |e: &AuditEntry| -> Vec<_> { e.changes.iter().map(|c| (c.field, c.old.clone(), c.new.clone())).collect() };
    ensure!(long(&entries[8]) == [(AuditField::Timeout, "0".into(), "3600".into())], "{:?}", entries[8]);
    let lifted = long(&entries[7]);
    ensure!(lifted[0] == (AuditField::Timeout, "3600".into(), "0".into()), "{lifted:?}");
    let left: u32 = lifted[1].1.parse()?;
    ensure!(lifted[1].0 == AuditField::TimeoutLeft && (3400..=3600).contains(&left), "{lifted:?}");
    // Back to what their role gives them.
    ensure!(pc.log()? == entries);
    let brock = connect("brock")?;
    brock.send(ClientMsg::FetchAuditLog { before: None, filter: AuditFilter::Members });
    ensure!(brock.refusal()?.contains("permission"));

    println!("all good");
    Ok(())
}
