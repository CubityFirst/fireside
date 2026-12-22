//! End-to-end test of webhooks and app commands: starts its own server on free local ports, with
//! two made-up identities, posts to webhooks with `curl`, and answers commands from a small app
//! of its own.
//!
//! ```text
//! cargo build -p fireside-server
//! cargo run -p fireside-core --example integrations_e2e -- <fireside-server binary> <empty scratch dir>
//! ```
//!
//! Nothing leaves this machine. It takes about 20 seconds, half of it waiting for the server to
//! give up on a request that never finishes.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Process, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::{Command, CoreHandle, Event, ServerEvent, store};
use fireside_proto::integration::{AppSetup, CommandInfo, IntegrationAction, SecretFor};
use fireside_proto::{AdminAction, ChannelId, ChannelKind, ClientMsg, ImageHash, ServerMsg, TextMessage};
use sha2::{Digest, Sha256};

const TIMEOUT: Duration = Duration::from_secs(20);

/// A running server, stopped when it's dropped.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Setup {
    binary: PathBuf,
    data: PathBuf,
    log: PathBuf,
    address: SocketAddr,
    site: SocketAddr,
}

impl Setup {
    fn start(&self) -> anyhow::Result<Server> {
        let log = std::fs::File::options().create(true).append(true).open(&self.log)?;
        let child = Process::new(&self.binary)
            .arg("--data")
            .arg(&self.data)
            .env("RUST_LOG", "debug")
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;
        let server = Server(child);
        let deadline = Instant::now() + TIMEOUT;
        while TcpStream::connect(self.site).is_err() {
            ensure!(Instant::now() < deadline, "the server didn't start; see {}", self.log.display());
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(server)
    }
}

struct Client {
    name: &'static str,
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    text: ChannelId,
}

impl Client {
    fn connect(name: &'static str, dir: &Path, server: SocketAddr, key: Option<String>) -> anyhow::Result<Self> {
        let paths = store::Paths { dir: dir.join(name) };
        let mut identity = store::load_or_create_identity(&paths.identity())?;
        identity.nickname = name.to_owned();
        identity.save(&paths.identity())?;
        let (tx, rx) = mpsc::channel();
        let config = fireside_core::CoreConfig {
            identity,
            paths,
            auto_update_check: false,
            self_mute: true,
            self_deaf: false,
            audio: Default::default(),
        };
        let core = fireside_core::start(config, move |e| drop(tx.send(e)));
        core.send(Command::Connect { server: 1, address: server.to_string(), fingerprint: None, privilege_key: key });
        let mut client = Self { name, core, rx, text: 0 };
        client.text = client.wait("connected", |e| match e {
            ServerEvent::Connected { channels, .. } => Some(channels.iter().find(|c| c.kind == ChannelKind::Text)?.id),
            _ => None,
        })?;
        Ok(client)
    }

    fn wait<T>(&self, what: &str, mut pick: impl FnMut(ServerEvent) -> Option<T>) -> anyhow::Result<T> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self.rx.recv_timeout(left).with_context(|| format!("[{}] timed out: {what}", self.name))?;
            let Event::Server { event, .. } = event else { continue };
            match &event {
                ServerEvent::Rejected(why) => bail!("[{}] rejected: {why}", self.name),
                ServerEvent::Message(ServerMsg::Error { message }) => println!("[{}] told: {message}", self.name),
                _ => {}
            }
            if let Some(found) = pick(event) {
                println!("[{}] ok: {what}", self.name);
                return Ok(found);
            }
        }
    }

    fn send(&self, msg: ClientMsg) {
        self.core.send(Command::Send { server: 1, msg });
    }

    fn change(&self, id: u32, action: IntegrationAction) {
        self.send(ClientMsg::Admin(AdminAction::Integration { id, action }));
    }

    /// Why change `id` was refused.
    fn refusal(&self, id: u32, what: &str) -> anyhow::Result<String> {
        self.wait(what, |e| match e {
            ServerEvent::Message(ServerMsg::IntegrationDone { id: done, error, .. }) if done == id => Some(error),
            _ => None,
        })?
        .context("it was accepted")
    }

    /// The secret change `id` made.
    fn secret(&self, id: u32, what: &str) -> anyhow::Result<(SecretFor, String)> {
        let (of, secret) = self
            .wait(what, |e| match e {
                ServerEvent::Message(ServerMsg::IntegrationDone { id: done, secret, .. }) if done == id => Some(secret),
                _ => None,
            })?
            .context("no secret")?;
        Ok((of, secret.0))
    }

    /// Waits until this client has the picture `hash` to show.
    fn picture(&self, hash: ImageHash) -> anyhow::Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self.rx.recv_timeout(left).with_context(|| format!("[{}] never got a picture", self.name))?;
            if matches!(event, Event::ImageReady { hash: h, .. } if h == hash) {
                println!("[{}] ok: has the picture", self.name);
                return Ok(());
            }
        }
    }

    /// The next message in the channel.
    fn message(&self, what: &str) -> anyhow::Result<TextMessage> {
        self.wait(what, |e| match e {
            ServerEvent::Message(ServerMsg::Text(m)) => Some(m),
            _ => None,
        })
    }

    /// Runs a command, and says what it was told once it's done.
    fn run(&self, id: u32, app: i64, command: &str, arguments: &str) -> anyhow::Result<Option<String>> {
        self.send(ClientMsg::RunCommand {
            id,
            channel: self.text,
            app,
            command: command.into(),
            arguments: arguments.into(),
        });
        self.wait(&format!("/{command} is done"), |e| match e {
            ServerEvent::Message(ServerMsg::CommandDone { id: done, error, .. }) if done == id => Some(error),
            _ => None,
        })
    }
}

/// POSTs `body` the way the README says to. The status and the answer.
fn curl(url: &str, body: &str, extra: &[&str]) -> anyhow::Result<(u16, String)> {
    curl_as("application/json", url, body, extra)
}

fn curl_as(content_type: &str, url: &str, body: &str, extra: &[&str]) -> anyhow::Result<(u16, String)> {
    let out = Process::new("curl")
        .args(["-sS", "-i", "-w", "\n%{http_code}", "-H", &format!("Content-Type: {content_type}"), "-d", body])
        .args(extra)
        .arg(url)
        .output()
        .context("running curl")?;
    ensure!(out.status.success(), "curl: {}", String::from_utf8_lossy(&out.stderr));
    let text = String::from_utf8(out.stdout)?;
    let (answer, status) = text.rsplit_once('\n').context("no status")?;
    Ok((status.trim().parse()?, answer.to_owned()))
}

fn expect(what: &str, got: (u16, String), status: u16) -> anyhow::Result<String> {
    ensure!(got.0 == status, "{what}: expected {status}, got {} {}", got.0, got.1);
    println!("ok: {what}: {status}");
    Ok(got.1)
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> String {
    // Secrets are shorter than a block.
    let pad = |with: u8| -> Vec<u8> { (0..64).map(|i| key.get(i).unwrap_or(&0) ^ with).collect() };
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(message).finalize();
    hex::encode(Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize())
}

/// What the app does with one request: checks the signature, then answers by command.
fn answer(stream: &mut TcpStream, secret: &str) -> anyhow::Result<serde_json::Value> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let (mut length, mut timestamp, mut signature) = (0, String::new(), String::new());
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let Some((name, value)) = line.trim().split_once(": ") else {
            if line.trim().is_empty() {
                break;
            }
            continue;
        };
        match name.to_ascii_lowercase().as_str() {
            "content-length" => length = value.parse()?,
            "x-fireside-timestamp" => timestamp = value.to_owned(),
            "x-fireside-signature" => signature = value.to_owned(),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let signed = [timestamp.as_bytes(), b".", &body].concat();
    let good = signature == format!("v1={}", hmac_sha256(secret.as_bytes(), &signed));
    let request: serde_json::Value = serde_json::from_slice(&body)?;
    let said = request["arguments"].as_str().unwrap_or_default();
    let (status, answer) = match request["command"].as_str() {
        _ if !good => ("401 Unauthorized", String::new()),
        Some("quiet") => ("204 No Content", String::new()),
        Some("moved") => ("302 Found\r\nLocation: http://127.0.0.1:9/", String::new()),
        Some("slow") => {
            std::thread::sleep(Duration::from_secs(4));
            ("200 OK", serde_json::json!({ "text": "too late" }).to_string())
        }
        _ => ("200 OK", serde_json::json!({ "text": format!("You said: {said} @everyone") }).to_string()),
    };
    let _ =
        write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}", answer.len());
    ensure!(good, "a bad signature");
    Ok(request)
}

/// Every place under `dir` that has `secret` in it.
fn found_in(dir: &Path, secret: &str) -> anyhow::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            found.extend(found_in(&path, secret)?);
        } else if std::fs::read(&path)?.windows(secret.len()).any(|w| w == secret.as_bytes()) {
            found.push(path);
        }
    }
    Ok(found)
}

fn main() -> anyhow::Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [binary, dir] = args.as_slice() else {
        bail!("usage: integrations_e2e <fireside-server binary> <empty scratch dir>");
    };
    std::fs::create_dir_all(dir)?;
    ensure!(std::fs::read_dir(dir)?.next().is_none(), "{} isn't empty", dir.display());

    let bot = TcpListener::bind("127.0.0.1:0")?;
    let bot_address = bot.local_addr()?;
    let setup = Setup {
        binary: binary.clone(),
        data: dir.join("data"),
        log: dir.join("server.log"),
        address: UdpSocket::bind("127.0.0.1:0")?.local_addr()?,
        site: TcpListener::bind("127.0.0.1:0")?.local_addr()?,
    };
    std::fs::create_dir_all(&setup.data)?;
    std::fs::write(
        setup.data.join("config.toml"),
        format!(
            "bind = \"{}\"\nmin_security_level = 0\n[web]\nenabled = true\ndomain = \"localhost\"\nhttp_bind = \"{}\"\n\
             [apps]\ntimeout_secs = 2\nallow_private = [\"{bot_address}\"]\n",
            setup.address, setup.site
        ),
    )?;
    let token = Process::new(binary).arg("--data").arg(&setup.data).args(["token", "--group", "admin"]).output()?;
    let token = String::from_utf8(token.stdout)?;
    let key = token.trim().rsplit(' ').next().context("no privilege key")?.to_owned();

    // The app.
    let app_secret = Arc::new(Mutex::new(String::new()));
    let (asked, requests) = mpsc::channel();
    let secret = app_secret.clone();
    std::thread::spawn(move || {
        for mut stream in bot.incoming().flatten() {
            let secret = secret.lock().unwrap().clone();
            let _ = asked.send(answer(&mut stream, &secret));
        }
    });

    let server = setup.start()?;
    let alice = Client::connect("Alice", dir, setup.address, Some(key))?;
    let bob = Client::connect("Bob", dir, setup.address, None)?;

    println!("\n-- a webhook");
    let channel = alice.text;
    alice.change(1, IntegrationAction::CreateWebhook { channel, name: "Bob".into(), avatar: None });
    let why = alice.refusal(1, "a member's name is refused")?;
    ensure!(why.contains("member's name"), "{why}");
    // A GIF of one pixel, in Alice's cache as if she'd just picked it.
    let picture = b"GIF89a\x01\0\x01\0\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x01\0\0;";
    let avatar = store::ImageStore::new(store::Paths { dir: dir.join("Alice") }.images()).put(picture)?;
    alice.change(2, IntegrationAction::CreateWebhook { channel, name: "Build alerts".into(), avatar: Some(avatar) });
    let (SecretFor::Webhook(webhook), old_url) = alice.secret(2, "a webhook and its URL")? else {
        bail!("not a webhook")
    };
    bob.picture(avatar)?;
    expect("a post", curl(&old_url, r#"{"text":"**lantern** passed @everyone @Bob"}"#, &[])?, 200)?;
    let m = bob.message("Bob sees it")?;
    ensure!(m.author_uid == format!("webhook.{webhook}") && m.author_nickname == "Build alerts", "{m:?}");
    ensure!(m.body == "**lantern** passed @everyone @Bob", "{m:?}");
    ensure!(m.pings.is_empty() && m.mass.is_none() && m.role_pings.is_empty(), "it pinged: {m:?}");

    println!("\n-- requests that are refused");
    let wrong = format!("{}/wrong", old_url.rsplit_once('/').context("no secret in the URL")?.0);
    expect("a wrong secret", curl(&wrong, r#"{"text":"hi"}"#, &[])?, 404)?;
    expect("not JSON", curl(&old_url, "hi", &[])?, 400)?;
    expect("no text", curl(&old_url, r#"{"text":" "}"#, &[])?, 400)?;
    expect("a GET", curl(&old_url, "", &["-G"])?, 405)?;
    expect("a form", curl_as("application/x-www-form-urlencoded", &old_url, "text=hi", &[])?, 415)?;
    let long = format!(r#"{{"text":"{}"}}"#, "x".repeat(17 * 1024));
    expect("a body that's too big", curl(&old_url, &long, &[])?, 413)?;
    let path = old_url.split_once("localhost").and_then(|(_, rest)| rest.split_once('/')).context("no path")?.1;
    let mut slow = TcpStream::connect(setup.site)?;
    slow.set_read_timeout(Some(TIMEOUT))?;
    write!(
        slow,
        "POST /{path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 20\r\n\r\n{{"
    )?;
    let (began, mut start) = (Instant::now(), [0; 12]);
    slow.read_exact(&mut start)?;
    ensure!(&start == b"HTTP/1.1 408", "a slow body: {}", String::from_utf8_lossy(&start));
    println!("ok: a body that never arrives: 408 after {:.0?}", began.elapsed());

    println!("\n-- too many");
    let limited = (0..40).find_map(|n| match curl(&old_url, r#"{"text":"again"}"#, &[]) {
        Ok((200, _)) => None,
        other => Some((n, other)),
    });
    let (sent, answer) = limited.context("40 at once were all let through")?;
    let answer = expect(&format!("after {sent} more at once"), answer?, 429)?;
    ensure!(answer.to_ascii_lowercase().contains("retry-after: "), "no Retry-After: {answer}");

    println!("\n-- an app");
    let setup_for = |endpoint: String| AppSetup {
        name: "Campfire".into(),
        avatar: None,
        endpoint,
        channels: vec![channel],
        commands: ["say", "quiet", "slow", "moved"]
            .map(|name| CommandInfo { name: name.into(), description: format!("Try {name}") })
            .to_vec(),
    };
    for refused in ["https://127.0.0.1:1/", "https://169.254.169.254/latest", "https://[::1]/", "http://1.1.1.1/"] {
        alice.change(3, IntegrationAction::SaveApp { app: None, setup: setup_for(refused.into()) });
        alice.refusal(3, &format!("{refused} is refused"))?;
    }
    alice.change(
        4,
        IntegrationAction::SaveApp { app: None, setup: setup_for(format!("http://{bot_address}/fireside")) },
    );
    let (SecretFor::App(app), secret) = alice.secret(4, "an app and its signing secret")? else { bail!("not an app") };
    *app_secret.lock().unwrap() = secret.clone();
    bob.wait("Bob is offered its commands", |e| match e {
        ServerEvent::Message(ServerMsg::Available(a)) => (a.commands.len() == 4).then_some(()),
        _ => None,
    })?;
    ensure!(bob.run(1, app, "say", "hello  there")?.is_none(), "/say failed");
    let request = requests.recv_timeout(TIMEOUT)??;
    let keys = |v: &serde_json::Value| v.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default();
    let mut top = keys(&request);
    top.sort();
    ensure!(top == ["arguments", "channel", "command", "id", "user", "version"], "the app was sent {request}");
    ensure!(request["user"]["name"] == "Bob" && request["arguments"] == "hello  there", "the app was sent {request}");
    let m = alice.wait("Alice sees the answer", |e| match e {
        ServerEvent::Message(ServerMsg::Text(m)) => (m.author_uid == format!("app.{app}")).then_some(m),
        _ => None,
    })?;
    ensure!(m.body == "> Bob used /say\nYou said: hello  there @everyone" && m.mass.is_none(), "{m:?}");
    ensure!(bob.run(2, app, "quiet", "")?.is_none(), "/quiet failed");
    for (id, command) in [(3, "slow"), (4, "moved")] {
        let why = bob.run(id, app, command, "")?.with_context(|| format!("/{command} worked"))?;
        println!("    /{command}: {why}");
    }

    println!("\n-- a new URL, and a restart");
    alice.change(5, IntegrationAction::RegenerateWebhook { webhook });
    let (_, url) = alice.secret(5, "a new URL")?;
    ensure!(url != old_url, "the same URL");
    expect("the old URL", curl(&old_url, r#"{"text":"old"}"#, &[])?, 404)?;
    drop((alice, bob));
    drop(server);
    let server = setup.start()?;
    let alice = Client::connect("Alice", dir, setup.address, None)?;
    let bob = Client::connect("Bob", dir, setup.address, None)?;
    expect("the new URL", curl(&url, r#"{"text":"back again"}"#, &[])?, 200)?;
    ensure!(bob.message("Bob sees it")?.body == "back again", "another message");
    ensure!(bob.run(1, app, "say", "still here?")?.is_none(), "/say failed after a restart");

    println!("\n-- the end");
    alice.change(6, IntegrationAction::DeleteWebhook { webhook });
    alice.change(7, IntegrationAction::DeleteApp { app });
    alice.wait("both are gone", |e| match e {
        ServerEvent::Message(ServerMsg::Integrations(l)) => (l.webhooks.is_empty() && l.apps.is_empty()).then_some(()),
        _ => None,
    })?;
    expect("a deleted webhook", curl(&url, r#"{"text":"hi"}"#, &[])?, 404)?;
    ensure!(bob.run(2, app, "say", "")?.is_some(), "a deleted app answered");
    drop((alice, bob));
    drop(server);

    // Webhook secrets aren't anywhere on disk; the app's was in the database until now.
    for url in [&old_url, &url] {
        let secret = url.rsplit('/').next().context("no secret")?;
        let found = found_in(dir, secret)?;
        ensure!(found.is_empty(), "a webhook's secret is in {found:?}");
    }
    let log = std::fs::read_to_string(&setup.log)?;
    ensure!(!log.contains(&secret) && !log.contains("hello  there"), "the log has a secret or a command's text");
    println!("ok: no secret in the server's data or log ({} lines at debug level)", log.lines().count());
    println!("\nall good");
    Ok(())
}
