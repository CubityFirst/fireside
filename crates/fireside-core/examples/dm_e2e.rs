//! End-to-end test of direct messages against a running server, with two identities.
//!
//! ```text
//! cargo run -p fireside-core --example dm_e2e -- "fireside://localhost:7799?fp=..." <scratch dir>
//! ```
//!
//! Uses `<scratch dir>/alice` and `<scratch dir>/bob` as the two clients' data directories (like
//! two `FIRESIDE_HOME`s), and checks, in order:
//!
//! 1. **live:** Alice messages Bob while both are online; Bob gets it at once.
//! 2. **store and forward:** Bob goes offline, Alice sends, the server stores it, Bob reconnects
//!    and gets it.
//! 3. **local queue:** Alice goes offline and sends; the message waits on her machine (and
//!    survives a restart of her client), then goes out when she reconnects.
//! 4. **reply** from Bob, and **no redelivery** after acknowledgement.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use fireside_core::dm::{Conversation, DmCommand, DmEvent};
use fireside_core::{Command, CoreHandle, Event, ServerEvent, invite, store};
use fireside_proto::ServerMsg;

const TIMEOUT: Duration = Duration::from_secs(15);

struct Client {
    name: &'static str,
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    uid: String,
    address: String,
    fingerprint: Option<String>,
    /// Latest copy of each conversation.
    conversations: std::collections::HashMap<String, Conversation>,
    reachable: std::collections::BTreeSet<String>,
}

impl Client {
    fn start(name: &'static str, dir: &Path, address: &str, fingerprint: Option<String>) -> anyhow::Result<Self> {
        let paths = store::Paths { dir: dir.to_path_buf() };
        let mut identity = store::load_or_create_identity(&paths.identity())?;
        if identity.nickname != name {
            identity.nickname = name.to_owned();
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
        Ok(Self {
            name,
            core,
            rx,
            uid,
            address: address.to_owned(),
            fingerprint,
            conversations: Default::default(),
            reachable: Default::default(),
        })
    }

    fn connect(&self) {
        self.core.send(Command::Connect {
            server: 1,
            address: self.address.clone(),
            fingerprint: self.fingerprint.clone(),
            privilege_key: None,
        });
    }

    fn dm(&self, command: DmCommand) {
        self.core.send(Command::Dm(command));
    }

    /// Handles events until `done` says so, keeping conversation copies up to date.
    fn wait(&mut self, what: &str, mut done: impl FnMut(&Self, &Event) -> bool) -> anyhow::Result<()> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let event = self.rx.recv_timeout(left).with_context(|| format!("[{}] timed out: {what}", self.name))?;
            match &event {
                Event::Dm(DmEvent::Conversation(c)) => {
                    self.conversations.insert(c.contact.uid.clone(), (**c).clone());
                }
                Event::Dm(DmEvent::Reachable(r)) => self.reachable = r.clone(),
                Event::Dm(DmEvent::Problem { message, .. }) => println!("[{}] problem: {message}", self.name),
                Event::Server { event: ServerEvent::Rejected(r), .. } => bail!("[{}] rejected: {r}", self.name),
                _ => {}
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

    fn conversation(&self, peer: &str) -> Option<&Conversation> {
        self.conversations.get(peer)
    }

    /// Bodies received from `peer`, in order.
    fn received(&self, peer: &str) -> Vec<String> {
        self.conversation(peer)
            .map(|c| c.messages.iter().filter(|m| !m.outgoing).map(|m| m.body.clone()).collect())
            .unwrap_or_default()
    }

    fn has_received(&self, peer: &str, body: &str) -> bool {
        self.received(peer).iter().any(|b| b == body)
    }

    fn stored(&self, peer: &str, body: &str) -> bool {
        self.conversation(peer).is_some_and(|c| c.messages.iter().any(|m| m.body == body && !m.stored_on.is_empty()))
    }

    fn queued(&self, peer: &str, body: &str) -> bool {
        self.conversation(peer).is_some_and(|c| c.messages.iter().any(|m| m.body == body && m.queued()))
    }

    /// Stops the core and waits a moment for it to close its connections.
    fn stop(self) {
        drop(self.core);
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()))
        .init();
    let mut args = std::env::args().skip(1);
    let link = args.next().context("usage: dm_e2e <invite link> <scratch dir>")?;
    let scratch = PathBuf::from(args.next().context("usage: dm_e2e <invite link> <scratch dir>")?);
    let invite = invite::parse(&link).map_err(anyhow::Error::msg)?;
    let (alice_dir, bob_dir) = (scratch.join("alice"), scratch.join("bob"));

    let mut alice = Client::start("alice", &alice_dir, &invite.address, invite.fingerprint.clone())?;
    let mut bob = Client::start("bob", &bob_dir, &invite.address, invite.fingerprint.clone())?;
    let (a_uid, b_uid) = (alice.uid.clone(), bob.uid.clone());
    bob.connect();
    bob.wait_connected()?;
    alice.connect();
    alice.wait_connected()?;

    // 1. Live delivery.
    alice.dm(DmCommand::Open { server: 1, uid: b_uid.clone() });
    alice.wait("conversation opened", |_, e| matches!(e, Event::Dm(DmEvent::Opened(u)) if *u == b_uid))?;
    alice.dm(DmCommand::Send { peer: b_uid.clone(), body: "live hello".into(), reply: None });
    alice.wait("server stored the live message", |c, _| c.stored(&b_uid, "live hello"))?;
    bob.wait("live message arrived", |c, _| c.has_received(&a_uid, "live hello"))?;
    let conv = bob.conversation(&a_uid).unwrap();
    if conv.contact.nickname != "alice" || conv.unread != 1 {
        bail!("bob's view of alice is off: {:?} unread {}", conv.contact.nickname, conv.unread);
    }
    println!("PASS 1: live delivery");

    // 2. Store and forward: Bob offline.
    bob.core.send(Command::Disconnect { server: 1 });
    bob.wait("disconnected", |_, e| matches!(e, Event::Server { event: ServerEvent::Disconnected { .. }, .. }))?;
    alice.wait("bob left", |_, e| {
        matches!(e, Event::Server { event: ServerEvent::Message(ServerMsg::UserLeft { .. }), .. })
    })?;
    if !alice.reachable.contains(&b_uid) {
        bail!("bob should still count as reachable through the server he's been seen on");
    }
    alice.dm(DmCommand::Send { peer: b_uid.clone(), body: "stored while you were away".into(), reply: None });
    alice.wait("server stored it for offline bob", |c, _| c.stored(&b_uid, "stored while you were away"))?;
    bob.connect();
    bob.wait("stored message delivered on connect", |c, _| c.has_received(&a_uid, "stored while you were away"))?;
    println!("PASS 2: offline store and forward");

    // 3. Local queue: Alice offline, then her client restarts, then she reconnects.
    alice.core.send(Command::Disconnect { server: 1 });
    alice.wait("bob unreachable while offline", |c, _| !c.reachable.contains(&b_uid))?;
    alice.dm(DmCommand::Send { peer: b_uid.clone(), body: "queued on my machine".into(), reply: None });
    alice.wait("message queued locally", |c, _| c.queued(&b_uid, "queued on my machine"))?;
    alice.stop();
    let mut alice = Client::start("alice", &alice_dir, &invite.address, invite.fingerprint.clone())?;
    alice.wait("queued message survived a restart", |c, _| c.queued(&b_uid, "queued on my machine"))?;
    alice.connect();
    alice.wait("queued message stored after reconnecting", |c, _| c.stored(&b_uid, "queued on my machine"))?;
    bob.wait("queued message arrived", |c, _| c.has_received(&a_uid, "queued on my machine"))?;
    println!("PASS 3: local queue, persisted across a restart, flushed on connect");

    // 4. Reply, then check nothing is delivered twice.
    bob.dm(DmCommand::Send { peer: a_uid.clone(), body: "got all three".into(), reply: None });
    alice.wait("reply arrived", |c, _| c.has_received(&b_uid, "got all three"))?;
    bob.dm(DmCommand::MarkRead { peer: a_uid.clone() });
    bob.wait("marked read", |c, _| c.conversation(&a_uid).is_some_and(|c| c.unread == 0))?;
    bob.core.send(Command::Disconnect { server: 1 });
    bob.wait("disconnected", |_, e| matches!(e, Event::Server { event: ServerEvent::Disconnected { .. }, .. }))?;
    bob.connect();
    bob.wait_connected()?;
    std::thread::sleep(Duration::from_secs(2));
    while let Ok(event) = bob.rx.try_recv() {
        if let Event::Dm(DmEvent::Conversation(c)) = event {
            bob.conversations.insert(c.contact.uid.clone(), *c);
        }
    }
    let got = bob.received(&a_uid);
    let expected = ["live hello", "stored while you were away", "queued on my machine"];
    if got != expected || bob.conversation(&a_uid).unwrap().unread != 0 {
        bail!("bob's history is wrong after reconnecting: {got:?}");
    }
    println!("PASS 4: reply delivered; acknowledged messages aren't delivered again");

    // The history on disk is what both clients will show next time.
    for (name, dir) in [("alice", &alice_dir), ("bob", &bob_dir)] {
        let files: Vec<_> = std::fs::read_dir(dir.join("dms"))?.flatten().map(|e| e.path()).collect();
        println!("[{name}] history files: {files:?}");
    }
    alice.stop();
    bob.stop();
    println!("ALL PASSED");
    Ok(())
}
