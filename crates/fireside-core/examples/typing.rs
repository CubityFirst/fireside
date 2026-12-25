//! End-to-end check of typing indicators against a running server, with two identities.
//!
//! ```text
//! cargo run -p fireside-core --example typing -- "<invite>" <scratch dir>
//! ```
//!
//! Uses `<scratch dir>/alice` and `<scratch dir>/bob` as the two clients' data directories. Alice
//! sends three typing notices back to back in the first text channel, one in a voice channel's chat
//! (if there is one), then a message. Bob should see exactly one typing notice from Alice in each (the
//! rest are throttled) before the message, and Alice none of her own.

use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use fireside_core::{Command, CoreHandle, Event, ServerEvent, invite, store};
use fireside_proto::{Channel, ChannelKind, ClientMsg, ServerMsg, SessionId};

struct Client {
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
}

impl Client {
    fn start(name: &str, dir: &Path, link: &str) -> anyhow::Result<Self> {
        let paths = store::Paths { dir: dir.to_path_buf() };
        let mut identity = store::load_or_create_identity(&paths.identity())?;
        identity.nickname = name.to_owned();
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
        let invite = invite::parse(link).map_err(anyhow::Error::msg)?;
        core.send(Command::Connect {
            server: 1,
            address: invite.address,
            fingerprint: invite.fingerprint,
            privilege_key: None,
        });
        Ok(Self { core, rx })
    }

    /// Waits for the welcome: our session and the channel list.
    fn connected(&self) -> anyhow::Result<(SessionId, Vec<Channel>)> {
        loop {
            match self.rx.recv_timeout(Duration::from_secs(15)).context("no welcome")? {
                Event::Server { event: ServerEvent::Connected { session, channels, .. }, .. } => {
                    return Ok((session, channels));
                }
                Event::Server { event: ServerEvent::Rejected(r), .. } => bail!("rejected: {r}"),
                _ => {}
            }
        }
    }

    /// Every server message that arrives within `wait`.
    fn messages(&self, wait: Duration) -> Vec<ServerMsg> {
        let end = Instant::now() + wait;
        let mut out = Vec::new();
        while let Ok(event) = self.rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            if let Event::Server { event: ServerEvent::Message(msg), .. } = event {
                out.push(msg);
            }
        }
        out
    }
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [link, dir] = args.as_slice() else { bail!("usage: typing <invite> <scratch dir>") };
    let dir = Path::new(dir);
    let alice = Client::start("alice", &dir.join("alice"), link)?;
    let (alice_session, channels) = alice.connected()?;
    let bob = Client::start("bob", &dir.join("bob"), link)?;
    bob.connected()?;
    alice.messages(Duration::from_millis(500)); // Bob joining.

    let text = channels.iter().find(|c| c.kind == ChannelKind::Text).context("no text channel")?.id;
    let voice = channels.iter().find(|c| c.kind == ChannelKind::Voice).map(|c| c.id);
    let send = |msg| alice.core.send(Command::Send { server: 1, msg });
    for _ in 0..3 {
        send(ClientMsg::Typing { channel: text });
    }
    if let Some(voice) = voice {
        std::thread::sleep(Duration::from_millis(1100)); // Past the throttle.
        send(ClientMsg::Typing { channel: voice });
    }
    send(ClientMsg::SendText {
        channel: text,
        body: "typed it".into(),
        pings: Vec::new(),
        role_pings: Vec::new(),
        reply_to: None,
        attachments: Vec::new(),
    });

    let seen: Vec<ServerMsg> = bob
        .messages(Duration::from_secs(2))
        .into_iter()
        .filter(|m| matches!(m, ServerMsg::Typing { .. } | ServerMsg::Text(_)))
        .collect();
    for m in &seen {
        println!("bob got {m:?}");
    }
    let typing: Vec<_> = seen.iter().filter(|m| matches!(m, ServerMsg::Typing { .. })).cloned().collect();
    let expected: Vec<_> = std::iter::once(text)
        .chain(voice)
        .map(|channel| ServerMsg::Typing { channel, session: alice_session })
        .collect();
    if typing != expected {
        bail!("bob should see one typing notice from alice in each channel, {expected:?}, got {typing:?}");
    }
    if !matches!(seen.last(), Some(ServerMsg::Text(m)) if m.body == "typed it") {
        bail!("bob should get the message after the typing notice");
    }
    let own = alice.messages(Duration::from_millis(500));
    if own.iter().any(|m| matches!(m, ServerMsg::Typing { .. })) {
        bail!("alice got her own typing notice");
    }
    println!("ok: one typing notice per channel, throttled repeats dropped, none echoed");
    Ok(())
}
