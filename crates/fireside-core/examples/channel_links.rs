//! End-to-end check of links to channels in chat, on a real server with three identities, an older
//! app and IRC. No audio: everyone stays muted, with no devices.
//!
//! ```text
//! cargo build -p fireside-server
//! cargo run -p fireside-core --example channel_links -- target/debug/fireside-server <new scratch dir>
//! ```
//!
//! It runs the server itself, with its data and every identity in the scratch directory, on
//! 127.0.0.1 (UDP port `PORT`, 7961 unless set, and IRC on the two TCP ports after it). Alice is the
//! admin, and Bob and Carol are members. Carol's app is this example built from a version before
//! links, if `OLD_CLIENT` names it; it needs nothing a version that old doesn't have.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command as Process, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::{Command, CoreHandle, Event, ServerEvent, store};
use fireside_proto::{
    AdminAction, Channel, ChannelId, ChannelKind, ClientMsg, EVERYONE_ROLE, MessageId, PROTOCOL_VERSION, Permissions,
    ServerMsg, TextMessage,
};

const TIMEOUT: Duration = Duration::from_secs(15);

/// A process, stopped when dropped.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_server(exe: &Path, data: &Path, port: u16) -> anyhow::Result<Running> {
    let log = std::fs::File::create(data.join("server.log"))?;
    let child =
        Process::new(exe).arg("--data").arg(data).stdout(log.try_clone()?).stderr(log).spawn().context("the server")?;
    println!("[server] pid {} on port {port}", child.id());
    let server = Running(child);
    // It listens for IRC last.
    let deadline = Instant::now() + TIMEOUT;
    while TcpStream::connect(("127.0.0.1", port + 1)).is_err() {
        ensure!(Instant::now() < deadline, "the server didn't start");
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(server)
}

/// Runs one of the server's commands and returns the key or password it made.
fn secret(exe: &Path, data: &Path, args: &[&str]) -> anyhow::Result<String> {
    let out = Process::new(exe).arg("--data").arg(data).args(args).stderr(Stdio::inherit()).output()?;
    ensure!(out.status.success(), "{args:?} failed");
    let text = String::from_utf8(out.stdout)?;
    // A password is indented on a line of its own; a key ends the first line.
    let line = text.lines().find(|l| l.starts_with("    ")).or(text.lines().next());
    line.and_then(|l| l.split_whitespace().last()).map(str::to_owned).context("no key printed")
}

struct Client {
    name: &'static str,
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    uid: String,
    channels: Vec<Channel>,
}

impl Client {
    fn connect(name: &'static str, dir: &Path, port: u16, key: Option<String>) -> anyhow::Result<Self> {
        let paths = store::Paths { dir: dir.join(name) };
        let mut identity = store::load_or_create_identity(&paths.identity())?;
        identity.nickname = name.to_owned();
        identity.save(&paths.identity())?;
        let uid = identity.uid().to_string();
        let (tx, rx) = mpsc::channel();
        let nothing: Option<fireside_core::AudioDevice> = Some("no such device".into());
        let config = fireside_core::CoreConfig {
            identity,
            paths,
            auto_update_check: false,
            self_mute: true,
            self_deaf: true,
            audio: fireside_core::AudioConfig {
                input_device: nothing.clone(),
                output_device: nothing,
                output_volume: 0.0,
                ..Default::default()
            },
        };
        let core = fireside_core::start(config, move |e| {
            let _ = tx.send(e);
        });
        let address = format!("127.0.0.1:{port}");
        core.send(Command::Connect { server: 1, address, fingerprint: None, privilege_key: key });
        let mut client = Self { name, core, rx, uid, channels: Vec::new() };
        client.channels = client.event("connecting", |e| match e {
            ServerEvent::Connected { channels, .. } => Some(channels),
            _ => None,
        })?;
        Ok(client)
    }

    fn event<T>(&mut self, what: &str, mut pick: impl FnMut(ServerEvent) -> Option<T>) -> anyhow::Result<T> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self.rx.recv_timeout(left).with_context(|| format!("[{}] timed out: {what}", self.name))?;
            let Event::Server { event, .. } = event else { continue };
            match &event {
                ServerEvent::Rejected(why) => bail!("[{}] rejected: {why}", self.name),
                ServerEvent::Message(ServerMsg::Error { message }) => bail!("[{}] refused: {message}", self.name),
                ServerEvent::Message(ServerMsg::ChannelsUpdated(channels)) => self.channels = channels.clone(),
                _ => {}
            }
            if let Some(found) = pick(event) {
                return Ok(found);
            }
        }
    }

    fn ask<T>(&mut self, msg: ClientMsg, mut pick: impl FnMut(ServerMsg) -> Option<T>) -> anyhow::Result<T> {
        let what = format!("{msg:?}");
        self.core.send(Command::Send { server: 1, msg });
        self.event(&what, |e| match e {
            ServerEvent::Message(m) => pick(m),
            _ => None,
        })
    }

    /// Sends `body` as it is, and returns it as the server passed it on.
    fn say(&mut self, channel: ChannelId, body: &str) -> anyhow::Result<TextMessage> {
        let uid = self.uid.clone();
        self.ask(text(channel, body, None), |m| match m {
            ServerMsg::Text(t) if t.author_uid == uid => Some(t),
            _ => None,
        })
    }

    fn edit(&mut self, channel: ChannelId, message: MessageId, body: &str) -> anyhow::Result<String> {
        let body = body.to_owned();
        let edit = ClientMsg::EditMessage { channel, message, body, pings: Vec::new(), role_pings: Vec::new() };
        self.ask(edit, |m| match m {
            ServerMsg::MessageEdited(t) if t.id == message => Some(t.body),
            _ => None,
        })
    }

    /// Every message in `channel`: its id and what it says, and what the one it answers does.
    fn history(&mut self, channel: ChannelId) -> anyhow::Result<Vec<(MessageId, String)>> {
        let messages = self.ask(ClientMsg::FetchHistory { channel }, |m| match m {
            ServerMsg::History { channel: c, messages } if c == channel => Some(messages),
            _ => None,
        })?;
        let line = |m: TextMessage| {
            let answers = m.reply.and_then(|r| r.original).map(|o| format!(" <- {}", o.snippet));
            (m.id, format!("{}{}", m.body, answers.unwrap_or_default()))
        };
        Ok(messages.into_iter().map(line).collect())
    }

    fn change(&mut self, action: AdminAction) -> anyhow::Result<()> {
        self.ask(ClientMsg::Admin(action), |m| matches!(m, ServerMsg::ChannelsUpdated(_)).then_some(()))
    }

    fn create(&mut self, name: &str, kind: ChannelKind) -> anyhow::Result<ChannelId> {
        self.change(AdminAction::CreateChannel { name: name.into(), kind, category: None })?;
        self.channels.iter().find(|c| c.name == name).map(|c| c.id).context("not created")
    }

    fn rename(&mut self, channel: ChannelId, name: &str) -> anyhow::Result<()> {
        let c = self.channels.iter().find(|c| c.id == channel).context("no such channel")?;
        let (voice, topic, slow_mode_secs) = (c.voice, c.topic.clone(), c.slow_mode_secs);
        self.change(AdminAction::UpdateChannel { channel, name: name.into(), voice, topic, slow_mode_secs })
    }

    fn hide(&mut self, channel: ChannelId) -> anyhow::Result<()> {
        let (allow, change) = (Permissions::NONE, Permissions::VIEW_CHANNELS);
        self.change(AdminAction::SetChannelOverwrite { channel, role: EVERYONE_ROLE, change, allow, deny: change })
    }
}

fn text(channel: ChannelId, body: &str, reply_to: Option<MessageId>) -> ClientMsg {
    let (body, pings, role_pings, attachments) = (body.to_owned(), Vec::new(), Vec::new(), Vec::new());
    ClientMsg::SendText { channel, body, pings, role_pings, reply_to, attachments }
}

/// Carol, in a process of her own: `history <channel>` and `edit <channel> <message> <body>` on
/// stdin, answered on stdout with lines and an empty one.
fn carol(dir: &Path, port: u16) -> anyhow::Result<()> {
    let mut carol = Client::connect("carol", dir, port, None)?;
    println!("{PROTOCOL_VERSION}\n");
    for line in std::io::stdin().lines() {
        let line = line?;
        let mut words = line.splitn(4, ' ');
        let mut word = || words.next().context("too few words");
        match word()? {
            "history" => {
                let channel = word()?.parse()?;
                carol.history(channel)?.iter().for_each(|(_, body)| println!("{body}"));
            }
            "edit" => println!("{}", carol.edit(word()?.parse()?, word()?.parse()?, word()?)?),
            "say" => {
                let said = carol.say(word()?.parse()?, &format!("{} {}", word()?, word()?))?;
                println!("{}\n{}", said.id, said.body);
            }
            other => bail!("{other}?"),
        }
        println!();
    }
    Ok(())
}

struct Older {
    _running: Running,
    stdin: ChildStdin,
    lines: mpsc::Receiver<String>,
}

impl Older {
    fn start(exe: PathBuf, dir: &Path, port: u16) -> anyhow::Result<Self> {
        let mut child = Process::new(exe)
            .args(["carol", &dir.display().to_string(), &port.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("starting the older app")?;
        let stdin = child.stdin.take().context("stdin")?;
        let out = child.stdout.take().context("stdout")?;
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            BufReader::new(out).lines().map_while(Result::ok).try_for_each(|line| tx.send(line).ok());
        });
        let older = Self { _running: Running(child), stdin, lines };
        let version = older.answer()?.concat();
        ensure!(version.parse::<u32>()? < 50, "OLD_CLIENT is on protocol {version}, which has links");
        println!("[carol] an app on protocol {version}");
        Ok(older)
    }

    fn answer(&self) -> anyhow::Result<Vec<String>> {
        let mut answer = Vec::new();
        loop {
            match self.lines.recv_timeout(TIMEOUT).context("the older app said nothing")? {
                line if line.is_empty() => return Ok(answer),
                line => answer.push(line),
            }
        }
    }

    fn ask(&mut self, line: &str) -> anyhow::Result<Vec<String>> {
        writeln!(self.stdin, "{line}")?;
        let answer = self.answer()?;
        answer.iter().for_each(|l| println!("[carol] {l}"));
        Ok(answer)
    }
}

struct Irc {
    writer: TcpStream,
    reader: BufReader<TcpStream>,
}

impl Irc {
    fn connect(port: u16, password: &str) -> anyhow::Result<Self> {
        let stream = TcpStream::connect(("127.0.0.1", port))?;
        stream.set_read_timeout(Some(TIMEOUT))?;
        let mut irc = Self { writer: stream.try_clone()?, reader: BufReader::new(stream) };
        for line in [&format!("PASS {password}"), "NICK bobirc", "USER bob 0 * :bob"] {
            irc.line(line)?;
        }
        Ok(irc)
    }

    fn line(&mut self, line: &str) -> anyhow::Result<()> {
        self.writer.write_all(format!("{line}\r\n").as_bytes())?;
        Ok(())
    }

    fn until(&mut self, wanted: &str) -> anyhow::Result<String> {
        loop {
            let mut line = String::new();
            let read = self.reader.read_line(&mut line).with_context(|| format!("[irc] waiting for {wanted}"))?;
            ensure!(read > 0, "[irc] closed waiting for {wanted}");
            if line.contains(wanted) {
                println!("[irc] << {}", line.trim_end());
                return Ok(line.trim_end().to_owned());
            }
        }
    }
}

fn ok(what: &str) {
    println!("ok: {what}");
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [first, dir, port] = &args[..]
        && first == "carol"
    {
        return carol(Path::new(dir), port.parse()?);
    }
    let [exe, dir] = &args[..] else { bail!("usage: channel_links <fireside-server> <new scratch dir>") };
    let (exe, dir) = (Path::new(exe), Path::new(dir));
    ensure!(!dir.exists(), "{} exists: name a new directory", dir.display());
    let port = std::env::var("PORT").ok().map_or(Ok(7961), |p| p.parse())?;
    let data = dir.join("server");
    std::fs::create_dir_all(&data)?;
    let config = format!(
        "name = \"Links test\"\nbind = \"127.0.0.1:{port}\"\npublic_address = \"127.0.0.1:{port}\"\n\n[irc]\nenabled \
         = true\ntls_bind = \"127.0.0.1:{}\"\nplain_bind = \"127.0.0.1:{}\"\n",
        port + 2,
        port + 1
    );
    std::fs::write(data.join("config.toml"), config)?;
    let key = secret(exe, &data, &["token"])?;
    let _server = start_server(exe, &data, port)?;

    let mut alice = Client::connect("alice", dir, port, Some(key))?;
    let general = alice.channels.iter().find(|c| c.kind == ChannelKind::Text).context("no text channel")?.id;
    let raids = alice.create("Raid Night", ChannelKind::Text)?;
    let party = alice.create("Party", ChannelKind::Voice)?;
    let staff = alice.create("staff", ChannelKind::Text)?;
    alice.hide(staff)?;
    let mut bob = Client::connect("bob", dir, port, None)?;
    ensure!(bob.channels.iter().all(|c| c.id != staff), "Bob sees #staff");
    let mut old = match std::env::var_os("OLD_CLIENT") {
        Some(exe) => Some(Older::start(exe.into(), dir, port)?),
        None => {
            println!("no OLD_CLIENT: not checking an older app");
            None
        }
    };
    let password = secret(exe, &data, &["irc", "password", &bob.uid])?;
    let mut irc = Irc::connect(port + 1, &password)?;
    irc.until(" 366 ")?;

    // Alice sees #staff, so her message links it. Bob can't, and learns nothing by trying.
    let all = alice.say(general, "#raid night, then #Party, not #staff or #1")?;
    ensure!(all.body == format!("#!{raids}, then #!{party}, not #!{staff} or #1"), "{}", all.body);
    irc.until(":#raid-night, then Party (voice), not unknown channel or #1")?;
    let guess = bob.say(general, &format!("is there a #staff or #!{staff} or #!999"))?;
    ensure!(guess.body == format!("is there a #staff or #!{staff} or #!999"), "{}", guess.body);
    irc.until(":is there a #staff or unknown channel or unknown channel")?;
    alice.ask(text(general, "this one", Some(all.id)), |m| matches!(m, ServerMsg::Text(_)).then_some(()))?;
    irc.until(":this one")?;
    ok("names go in by id, and a hidden channel reads like one that never was");

    let before = "#Raid Night, then #Party, not unknown channel or #1";
    if let Some(old) = &mut old {
        let got = old.ask(&format!("history {general}"))?;
        ensure!(got[0] == before && got[2] == format!("this one <- {before}"), "{got:?}");
        ensure!(got[1] == "is there a #staff or unknown channel or unknown channel", "{got:?}");
        ok("an older app gets names, by what its person can see");
    }

    irc.line("PRIVMSG #general :see you in #raid-night")?;
    let from_irc = bob.event("the message from IRC", |e| match e {
        ServerEvent::Message(ServerMsg::Text(t)) if t.body.starts_with("see you") => Some(t.body),
        _ => None,
    })?;
    ensure!(from_irc == format!("see you in #!{raids}"), "{from_irc}");
    ok("a name typed on IRC is a link");

    let said = match &mut old {
        Some(old) => {
            let said = old.ask(&format!("say {general} meet in #raid night"))?;
            ensure!(said[1] == "meet in #Raid Night", "{said:?}");
            Some(said[0].clone())
        }
        None => None,
    };

    // The links follow their channels.
    alice.rename(raids, "dungeons")?;
    alice.rename(party, "Den")?;
    let edited = alice.edit(general, all.id, &format!("{}!", all.body))?;
    ensure!(edited == format!("{}!", all.body), "{edited}");
    irc.until("#dungeons, then Den (voice), not unknown channel or #1!")?;
    if let (Some(old), Some(said)) = (&mut old, said) {
        let got = old.ask(&format!("history {general}"))?;
        ensure!(got[0] == "#dungeons, then #Den, not unknown channel or #1!", "{got:?}");
        ensure!(got.last().is_some_and(|l| l == "meet in #dungeons"), "{got:?}");
        ensure!(old.ask(&format!("edit {general} {said} meet in #dungeons at 9"))? == ["meet in #dungeons at 9"]);
        let kept = bob.history(general)?.pop().context("no messages")?.1;
        ensure!(kept == format!("meet in #!{raids} at 9"), "{kept}");
    }
    ok("a rename shows everywhere, and edits keep the link");

    // Deleted, its id leads nowhere, and no new channel gets it.
    alice.change(AdminAction::DeleteChannel { channel: raids })?;
    let new = alice.create("Raid Night", ChannelKind::Text)?;
    ensure!(new > staff && new != raids, "{new} was {raids}'s");
    if let Some(old) = &mut old {
        let got = old.ask(&format!("history {general}"))?;
        ensure!(got[0] == "unknown channel, then #Den, not unknown channel or #1!", "{got:?}");
    }
    bob.say(general, &format!("gone: #!{raids}, new: #raid night"))?;
    irc.until(":gone: unknown channel, new: #raid-night")?;
    ok("a deleted channel's links lead nowhere, and a new one of the same name is another");

    println!("all checks passed");
    Ok(())
}
