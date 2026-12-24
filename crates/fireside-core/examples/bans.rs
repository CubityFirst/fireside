//! End-to-end check of kicks, bans and lifting them, against a server it starts itself on
//! free ports of this machine:
//!
//! ```text
//! cargo run -p fireside-core --example bans -- <fireside-server binary> <empty scratch dir>
//! ```
//!
//! Misty is the administrator, Ash is on two devices (one in voice, sharing) and on IRC, and Brock
//! mostly isn't connected. With a server from before [`bans::SINCE`] it checks what an app offers
//! there: kicking and banning people who are connected, with a reason.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::{Command, CoreHandle, Event, ServerEvent, store};
use fireside_proto::bans::{self, Ban};
use fireside_proto::integration::IntegrationAction;
use fireside_proto::video::{SCREEN_STREAM, ShareRequest, ShareSource};
use fireside_proto::{AdminAction, ChannelId, ChannelKind, ClientMsg, Permissions, RejectReason, ServerMsg, SessionId};

struct Server {
    binary: PathBuf,
    data: PathBuf,
    port: u16,
    irc: u16,
    child: Option<Child>,
}

impl Server {
    fn start(binary: &str, dir: &Path) -> anyhow::Result<Self> {
        let data = dir.join("server");
        std::fs::create_dir_all(&data)?;
        let port = UdpSocket::bind("127.0.0.1:0")?.local_addr()?.port();
        let free = || anyhow::Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port());
        let (irc, tls, site) = (free()?, free()?, free()?);
        std::fs::write(
            data.join("config.toml"),
            format!(
                "name = \"Bans\"\nbind = \"127.0.0.1:{port}\"\npublic_address = \"127.0.0.1:{port}\"\n\n[web]\nenabled = true\n\
                 domain = \"localhost\"\nhttp_bind = \"127.0.0.1:{site}\"\n\n[irc]\n\
                 enabled = true\ntls_bind = \"127.0.0.1:{tls}\"\nplain_bind = \"127.0.0.1:{irc}\"\n"
            ),
        )?;
        let mut server = Self { binary: binary.into(), data, port, irc, child: None };
        server.run()?;
        Ok(server)
    }

    fn run(&mut self) -> anyhow::Result<()> {
        let log = std::fs::File::options().create(true).append(true).open(self.data.join("server.log"))?;
        let child = Process::new(&self.binary)
            .arg("--data")
            .arg(&self.data)
            .stdout(log.try_clone()?)
            .stderr(log)
            .stdin(Stdio::null())
            .spawn()?;
        self.child = Some(child);
        let end = Instant::now() + Duration::from_secs(20);
        while TcpStream::connect(("127.0.0.1", self.irc)).is_err() {
            ensure!(Instant::now() < end, "the server didn't start");
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    /// Runs one of its commands and returns what it printed.
    fn command(&self, args: &[&str]) -> anyhow::Result<String> {
        let out = Process::new(&self.binary).arg("--data").arg(&self.data).args(args).output()?;
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        ensure!(out.status.success(), "{args:?} failed: {said}{}", String::from_utf8_lossy(&out.stderr));
        Ok(said)
    }

    /// A one-time key for the Admin role.
    fn admin_key(&self) -> anyhow::Result<String> {
        Ok(self.command(&["token"])?.split_whitespace().last().context("no key")?.to_owned())
    }

    fn irc(&self, uid: &str) -> anyhow::Result<Irc> {
        let said = self.command(&["irc", "password", uid])?;
        let password = said.lines().find_map(|l| l.strip_prefix("    ")).context("no password")?;
        let stream = TcpStream::connect(("127.0.0.1", self.irc))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut irc = Irc { reader: BufReader::new(stream.try_clone()?), stream };
        irc.send(&format!("PASS {password}\r\nNICK me\r\nUSER me 0 * :me"))?;
        Ok(irc)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Irc {
    reader: BufReader<TcpStream>,
    stream: TcpStream,
}

impl Irc {
    fn send(&mut self, line: &str) -> anyhow::Result<()> {
        Ok(self.stream.write_all(format!("{line}\r\n").as_bytes())?)
    }

    /// Reads until a line containing `needle`.
    fn until(&mut self, needle: &str) -> anyhow::Result<String> {
        loop {
            let mut line = String::new();
            ensure!(self.reader.read_line(&mut line)? > 0, "closed before {needle:?}");
            if line.starts_with("PING") {
                self.send(&line.replacen("PING", "PONG", 1))?;
            }
            if line.contains(needle) {
                return Ok(line.trim_end().to_owned());
            }
        }
    }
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
    /// Signs in as whoever `dir` holds, or says why the server refused.
    fn connect(name: &str, dir: &Path, port: u16, key: Option<&str>) -> anyhow::Result<Result<Self, RejectReason>> {
        let paths = store::Paths { dir: dir.to_path_buf() };
        let mut identity = store::load_or_create_identity(&paths.identity())?;
        identity.nickname = name.to_owned();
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
                    return Ok(Ok(Self { core, rx, uid, session, version, voice, text }));
                }
                Event::Server { event: ServerEvent::Rejected(r), .. } => return Ok(Err(r)),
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

    /// The first message `pick` accepts, waiting up to ten seconds. Earlier ones are dropped.
    fn next<T>(&self, what: &str, mut pick: impl FnMut(&ServerMsg) -> Option<T>) -> anyhow::Result<T> {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let event = self.rx.recv_timeout(left).with_context(|| format!("never heard: {what}"))?;
            if let Event::Server { event: ServerEvent::Message(msg), .. } = event
                && let Some(found) = pick(&msg)
            {
                return Ok(found);
            }
        }
    }

    fn removed(&self) -> anyhow::Result<(String, bool)> {
        self.next("being removed", |m| match m {
            ServerMsg::Kicked { reason, banned } => Some((reason.clone(), *banned)),
            _ => None,
        })
    }

    fn refusal(&self) -> anyhow::Result<String> {
        self.next("a refusal", |m| match m {
            ServerMsg::Error { message } => Some(message.clone()),
            _ => None,
        })
    }

    fn bans(&self) -> anyhow::Result<Vec<Ban>> {
        self.send(ClientMsg::FetchBans { after: None });
        self.next("the ban list", |m| match m {
            ServerMsg::Bans { bans, .. } => Some(bans.clone()),
            _ => None,
        })
    }

    /// Disconnects, once the server will have noticed.
    fn leave(self) {
        self.core.send(Command::Disconnect { server: 1 });
        while let Ok(event) = self.rx.recv_timeout(Duration::from_secs(5)) {
            if matches!(event, Event::Server { event: ServerEvent::Disconnected { .. }, .. }) {
                break;
            }
        }
    }
}

struct Cast {
    dir: PathBuf,
    port: u16,
}

impl Cast {
    fn try_connect(&self, name: &str, key: Option<&str>) -> anyhow::Result<Result<Client, RejectReason>> {
        Client::connect(name, &self.dir.join(name), self.port, key)
    }

    fn connect(&self, name: &str) -> anyhow::Result<Client> {
        self.try_connect(name, None)?.map_err(|r| anyhow::anyhow!("{name} was refused: {r}"))
    }

    fn banned(&self, name: &str, key: Option<&str>, why: &str) -> anyhow::Result<()> {
        match self.try_connect(name, key)? {
            Err(RejectReason::Banned { reason }) if reason == why => Ok(()),
            Err(other) => bail!("{name} was refused with {other:?}"),
            Ok(_) => bail!("{name} got in while banned"),
        }
    }
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [binary, dir] = args.as_slice() else { bail!("usage: bans <fireside-server> <empty scratch dir>") };
    let dir = Path::new(dir);
    let mut server = Server::start(binary, dir)?;
    let cast = Cast { dir: dir.to_path_buf(), port: server.port };

    let key = server.admin_key()?;
    let misty = cast.try_connect("misty", Some(&key))?.map_err(|r| anyhow::anyhow!("misty was refused: {r}"))?;
    let pc = cast.connect("ash")?;
    // The same person on another device.
    std::fs::create_dir_all(dir.join("ash-phone"))?;
    for entry in std::fs::read_dir(dir.join("ash"))? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            std::fs::copy(entry.path(), dir.join("ash-phone").join(entry.file_name()))?;
        }
    }
    let phone = Client::connect("ash", &dir.join("ash-phone"), server.port, None)?;
    let phone = phone.map_err(|r| anyhow::anyhow!("the phone was refused: {r}"))?;
    ensure!(pc.uid == phone.uid && pc.session != phone.session);

    if misty.version < bans::SINCE {
        println!("server speaks v{}: kicking and banning by session", misty.version);
        misty.admin(AdminAction::Kick { session: pc.session, reason: "calm down".into() });
        for device in [&pc, &phone] {
            ensure!(device.removed()? == ("calm down".into(), false));
        }
        let ash = cast.connect("ash")?;
        misty.admin(AdminAction::Ban { session: ash.session, reason: "last straw".into() });
        ensure!(ash.removed()? == ("last straw".into(), true));
        cast.banned("ash", None, "last straw")?;
        println!("all good");
        return Ok(());
    }

    println!("a kick ends every device, voice, the share and IRC, and they can come back");
    let mut irc = server.irc(&pc.uid)?;
    irc.until(" 001 ")?;
    pc.send(ClientMsg::JoinVoice { channel: pc.voice.context("no voice channel")? });
    let request =
        ShareRequest { source: ShareSource::Screen, width: 640, height: 360, fps: 5, sound: false, av1: false };
    pc.send(ClientMsg::StartVideo { stream: SCREEN_STREAM, request });
    let streams = |count: usize| {
        move |m: &ServerMsg| matches!(m, ServerMsg::VideoStreams(list) if list.len() == count).then_some(())
    };
    misty.next("the share", streams(1))?;
    misty.admin(AdminAction::Kick { session: phone.session, reason: "calm down".into() });
    for device in [&pc, &phone] {
        ensure!(device.removed()? == ("calm down".into(), false));
    }
    misty.next("the end of the share", streams(0))?;
    let closed = irc.until("ERROR")?;
    ensure!(closed.ends_with("Kicked: calm down"), "{closed}");
    let ash = cast.connect("ash")?;

    println!("a ban by UID reaches someone who isn't connected, and keeps them out every way in");
    let brock = cast.connect("brock")?;
    let brock_uid = brock.uid.clone();
    brock.leave();
    misty.admin(AdminAction::BanMember { uid: brock_uid.clone(), reason: "spam <@everyone> **links**".into() });
    let why = "spam <@everyone> **links**";
    cast.banned("brock", None, why)?;
    let key = server.admin_key()?;
    cast.banned("brock", Some(&key), why)?;
    let refused = server.irc(&brock_uid)?.until("ERROR")?;
    ensure!(refused.ends_with(&format!("Banned: {why}")), "{refused}");
    // Trying didn't use the key up.
    let oak = cast.try_connect("oak", Some(&key))?.map_err(|r| anyhow::anyhow!("oak was refused: {r}"))?;
    ensure!(oak.bans()?.len() == 1, "the key didn't make oak an administrator");

    println!("bans outlast a restart");
    misty.admin(AdminAction::Ban { session: ash.session, reason: String::new() });
    ensure!(ash.removed()? == (String::new(), true));
    server.stop();
    server.run()?;
    cast.banned("ash", None, "")?;
    cast.banned("brock", None, why)?;
    let misty = cast.connect("misty")?;
    let list = misty.bans()?;
    ensure!(
        list.len() == 2 && list.iter().all(|b| b.at.is_some() && b.by.as_ref().is_some_and(|b| b.uid == misty.uid))
    );
    let ash = cast.try_connect("ash", None)?;
    ensure!(ash.is_err());

    println!("bans go both ways between the app and IRC");
    let mut irc = server.irc(&misty.uid)?;
    irc.until(" 001 ")?;
    irc.send("MODE #general b")?;
    let entry = irc.until(&brock_uid)?;
    ensure!(entry.ends_with(why), "{entry}");
    irc.send(&format!("MODE #general -b *!*@{}", pc.uid))?;
    let lifted = misty.next("the ban lifted", |m| match m {
        ServerMsg::BanLifted { uid } => Some(uid.clone()),
        _ => None,
    })?;
    ensure!(lifted == pc.uid);
    let ash = cast.connect("ash")?;
    irc.send(&format!("MODE #general +b *!*@{} :over IRC", pc.uid))?;
    ensure!(ash.removed()? == ("over IRC".into(), true));
    let added = misty.next("the ban", |m| match m {
        ServerMsg::BanAdded(ban) => Some(ban.clone()),
        _ => None,
    })?;
    ensure!(added.uid == pc.uid && added.reason == "over IRC");
    misty.admin(AdminAction::Unban { uid: pc.uid.clone() });
    let ash = cast.connect("ash")?;

    println!("a webhook is paused by a ban over IRC, and works again once the app lifts it");
    let hooks = Permissions::MANAGE_WEBHOOKS;
    let role = AdminAction::CreateRole {
        name: "Hooks".into(),
        color: None,
        permissions: hooks,
        hoist: false,
        mentionable: false,
    };
    misty.admin(role);
    let role = misty.next("the new role", |m| match m {
        ServerMsg::RolesUpdated(roles) => roles.iter().find(|r| r.name == "Hooks").map(|r| r.id),
        _ => None,
    })?;
    misty.admin(AdminAction::SetMemberRole { uid: ash.uid.clone(), role, granted: true });
    ash.next("the role", |m| matches!(m, ServerMsg::UserUpdated(u) if u.roles.contains(&role)).then_some(()))?;
    let channel = ash.text.context("no text channel")?;
    let action = IntegrationAction::CreateWebhook { channel, name: "Build alerts".into(), avatar: None };
    ash.admin(AdminAction::Integration { id: 1, action });
    let url = ash.next("the webhook", |m| match m {
        ServerMsg::IntegrationDone { secret, .. } => Some(secret.clone().map(|(_, secret)| secret.0)),
        _ => None,
    })?;
    let url = url.context("no webhook was made")?;
    ensure!(post(&url)? == 200);
    misty.next("its message", |m| matches!(m, ServerMsg::Text(_)).then_some(()))?;
    irc.send(&format!("MODE #general +b *!*@{}", ash.uid))?;
    ensure!(ash.removed()?.1);
    let paused = |paused: bool| {
        misty.next("word to look again", |m| matches!(m, ServerMsg::Available(_)).then_some(()))?;
        misty.send(ClientMsg::FetchIntegrations);
        let list = misty.next("the webhooks", |m| match m {
            ServerMsg::Integrations(list) => Some(list.clone()),
            _ => None,
        })?;
        ensure!(list.webhooks.len() == 1 && list.webhooks[0].paused.is_some() == paused, "{list:?}");
        ensure!(post(&url)? == if paused { 403 } else { 200 });
        anyhow::Ok(())
    };
    paused(true)?;
    misty.admin(AdminAction::Unban { uid: ash.uid.clone() });
    paused(false)?;
    let ash = cast.connect("ash")?;

    println!("nobody removes the owner until the host says so");
    server.command(&["owner", "set", &ash.uid])?;
    let ban = || AdminAction::BanMember { uid: ash.uid.clone(), reason: String::new() };
    for action in [AdminAction::Kick { session: ash.session, reason: String::new() }, ban()] {
        misty.admin(action);
        let said = misty.refusal()?;
        ensure!(said.contains("owns this server"), "{said}");
    }
    irc.send(&format!("MODE #general +b *!*@{}", ash.uid))?;
    irc.until("owns this server")?;
    server.command(&["owner", "clear"])?;
    misty.admin(ban());
    ensure!(ash.removed()?.1);

    println!("a ban while they're connecting leaves them out");
    misty.admin(AdminAction::Unban { uid: brock_uid.clone() });
    for round in 0..12u64 {
        std::thread::scope(|scope| {
            let brock = scope.spawn(|| cast.try_connect("brock", None));
            std::thread::sleep(Duration::from_millis(round * 8));
            misty.admin(AdminAction::BanMember { uid: brock_uid.clone(), reason: "race".into() });
            match brock.join().expect("brock's thread")? {
                Err(RejectReason::Banned { .. }) => {}
                Err(other) => bail!("refused with {other:?}"),
                Ok(brock) => ensure!(brock.removed()?.1, "still connected"),
            }
            misty.admin(AdminAction::Unban { uid: brock_uid.clone() });
            misty.next("the ban lifted", |m| matches!(m, ServerMsg::BanLifted { .. }).then_some(()))
        })?;
    }
    println!("all good");
    Ok(())
}
