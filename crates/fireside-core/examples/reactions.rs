//! End-to-end check of who may add reactions, against a running server, with two identities.
//!
//! ```text
//! cargo run -p fireside-core --example reactions -- "<invite>" <scratch dir> <privilege key>
//! ```
//!
//! Uses `<scratch dir>/alice` and `<scratch dir>/bob` as the two clients' data directories. Alice
//! redeems the key (an administrator's), so use a scratch server. She makes the first text channel
//! read-only and denies Add new reactions there, then in order:
//!
//! 1. **join:** Bob joins the reactions Alice put on a message, but can't add another, there or
//!    the same one on another message.
//! 2. **last one:** Bob takes his back and joins again while hers is there; once both are gone he
//!    can't bring it back.
//! 3. **race:** over and over, Alice takes back the last one as Bob joins it. Both are told the
//!    same thing, which is what the server has.
//! 4. **allowed:** with the permission back, Bob adds a new one.
//!
//! A server from before [`reaction::JOIN_SINCE`] is expected to refuse Bob's joining too.

use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::{Command, CoreHandle, Event, ServerEvent, invite, store};
use fireside_proto::reaction::{self, Reaction};
use fireside_proto::{
    AdminAction, CHANNEL_PERMISSIONS, ChannelId, ChannelKind, ClientMsg, EVERYONE_ROLE, MessageId, Permissions,
    ServerMsg,
};

/// Long enough for anything still on its way over loopback.
const SETTLE: Duration = Duration::from_millis(400);
/// The race takes this many goes, paced to stay under the server's limit on reacting.
const ROUNDS: usize = 20;

struct Client {
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    uid: String,
}

impl Client {
    fn start(name: &str, dir: &Path, link: &str, privilege_key: Option<String>) -> anyhow::Result<Self> {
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
        let invite = invite::parse(link).map_err(anyhow::Error::msg)?;
        let (address, fingerprint) = (invite.address, invite.fingerprint);
        core.send(Command::Connect { server: 1, address, fingerprint, privilege_key });
        Ok(Self { core, rx, uid })
    }

    /// Waits for the welcome: the server's version and its first text channel.
    fn connected(&self) -> anyhow::Result<(u32, ChannelId)> {
        loop {
            match self.rx.recv_timeout(Duration::from_secs(15)).context("no welcome")? {
                Event::Server { event: ServerEvent::Connected { version, channels, .. }, .. } => {
                    let text = channels.iter().find(|c| c.kind == ChannelKind::Text).context("no text channel")?;
                    return Ok((version, text.id));
                }
                Event::Server { event: ServerEvent::Rejected(r), .. } => bail!("rejected: {r}"),
                _ => {}
            }
        }
    }

    fn send(&self, msg: ClientMsg) {
        self.core.send(Command::Send { server: 1, msg });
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

    /// Reacts, and says what came of it: what the server refused, if it did.
    fn react(&self, channel: ChannelId, message: MessageId, emoji: &str, add: bool) -> Option<String> {
        self.messages(Duration::ZERO);
        self.send(ClientMsg::React { channel, message, emoji: emoji.into(), add });
        refusal(&self.messages(SETTLE))
    }

    /// A message's reactions as the server has them.
    fn stored(&self, channel: ChannelId, message: MessageId) -> anyhow::Result<Vec<Reaction>> {
        self.send(ClientMsg::FetchHistory { channel });
        self.messages(SETTLE)
            .into_iter()
            .find_map(|m| match m {
                ServerMsg::History { messages, .. } => Some(messages),
                _ => None,
            })
            .and_then(|list| list.into_iter().find(|m| m.id == message))
            .map(|m| m.reactions)
            .context("the message isn't in history")
    }

    /// Reacts, and makes sure the server did it: silence alone could be a request it ignored.
    fn reacts(&self, channel: ChannelId, message: MessageId, emoji: &str, add: bool) -> anyhow::Result<()> {
        if let Some(e) = self.react(channel, message, emoji, add) {
            bail!("{emoji} (add: {add}) was refused: {e}");
        }
        self.check(channel, message, emoji, add)
    }

    /// Makes sure the server has us on a reaction, or not.
    fn check(&self, channel: ChannelId, message: MessageId, emoji: &str, on: bool) -> anyhow::Result<()> {
        let now = self.stored(channel, message)?;
        let is_on = now.iter().any(|r| reaction::same(&r.emoji, emoji) && r.by(&self.uid));
        ensure!(is_on == on, "expected to be on {emoji}: {on}, but the server has {now:?}");
        Ok(())
    }
}

fn refusal(msgs: &[ServerMsg]) -> Option<String> {
    msgs.iter().find_map(|m| match m {
        ServerMsg::Error { message } => Some(message.clone()),
        _ => None,
    })
}

/// Reactions as `(emoji, who)`.
fn listed(list: &[Reaction]) -> Vec<(&str, Vec<&str>)> {
    list.iter().map(|r| (r.emoji.as_str(), r.uids.iter().map(String::as_str).collect())).collect()
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [link, dir, key] = args.as_slice() else { bail!("usage: reactions <invite> <scratch dir> <privilege key>") };
    let dir = Path::new(dir);
    let alice = Client::start("alice", &dir.join("alice"), link, Some(key.clone()))?;
    let (version, channel) = alice.connected()?;
    let bob = Client::start("bob", &dir.join("bob"), link, None)?;
    bob.connected()?;
    alice.messages(SETTLE);
    println!("client v{}, server v{version}", fireside_proto::PROTOCOL_VERSION);

    let deny = |deny| {
        alice.send(ClientMsg::Admin(AdminAction::SetChannelOverwrite {
            channel,
            role: EVERYONE_ROLE,
            change: CHANNEL_PERMISSIONS,
            allow: Permissions::NONE,
            deny,
        }));
        refusal(&alice.messages(SETTLE)).map_or(Ok(()), |e| Err(anyhow::anyhow!("alice isn't an administrator: {e}")))
    };
    let post = |body: &str| {
        alice.send(ClientMsg::SendText {
            channel,
            body: body.into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
            reply_to: None,
            attachments: Vec::new(),
        });
        alice.messages(SETTLE).into_iter().find_map(|m| match m {
            ServerMsg::Text(m) => Some(m.id),
            _ => None,
        })
    };
    deny(Permissions::SEND_MESSAGES | Permissions::ADD_REACTIONS)?;
    let one = post("react to this").context("alice's message didn't come back")?;
    let two = post("and this").context("alice's message didn't come back")?;
    for emoji in ["👍", "\u{2764}\u{fe0f}"] {
        alice.reacts(channel, one, emoji, true)?;
    }

    if version < reaction::JOIN_SINCE {
        let refused = bob.react(channel, one, "👍", true).context("an older server refuses joining")?;
        bob.check(channel, one, "👍", false)?;
        println!("ok: this older server refuses joining without the permission: {refused:?}");
        deny(Permissions::NONE)?;
        bob.reacts(channel, one, "👍", true)?;
        println!("ok: with the permission he joins");
        return Ok(());
    }

    // The second spelled without its variation selector, which is the same emoji.
    for emoji in ["👍", "\u{2764}"] {
        // Checked below, once he's on both: the second comes back spelled in full.
        if let Some(e) = bob.react(channel, one, emoji, true) {
            bail!("bob may join {emoji}: {e}");
        }
    }
    let both = vec![alice.uid.as_str(), bob.uid.as_str()];
    let now = bob.stored(channel, one)?;
    ensure!(listed(&now) == [("👍", both.clone()), ("\u{2764}\u{fe0f}", both)], "both on both, got {now:?}");
    for (message, emoji) in [(one, "🎉"), (one, "👍🏽"), (two, "👍")] {
        let refused = bob.react(channel, message, emoji, true).context("a new reaction is refused")?;
        bob.check(channel, message, emoji, false)?;
        println!("refused {emoji}: {refused}");
    }
    ensure!(bob.stored(channel, two)?.is_empty(), "nothing on the other message");
    println!("ok: bob joins what's there in a read-only channel, and adds nothing else");

    bob.reacts(channel, one, "👍", false)?;
    bob.reacts(channel, one, "👍", true)?; // Hers is still there.
    alice.reacts(channel, one, "👍", false)?;
    bob.reacts(channel, one, "👍", false)?;
    ensure!(bob.react(channel, one, "👍", true).is_some(), "it's gone, so it would be a new one");
    let now = bob.stored(channel, one)?;
    ensure!(now.iter().all(|r| r.emoji != "👍"), "👍 is gone, got {now:?}");
    println!("ok: once its last person has gone, bob can't bring a reaction back");

    let mut joined = 0;
    for round in 0..ROUNDS {
        alice.reacts(channel, one, "🔥", true)?;
        bob.messages(Duration::ZERO);
        let before = bob.stored(channel, one)?;
        let leave = ClientMsg::React { channel, message: one, emoji: "🔥".into(), add: false };
        let join = ClientMsg::React { channel, message: one, emoji: "🔥".into(), add: true };
        // Taking turns at going first, so both ways round come up.
        if round % 2 == 0 {
            alice.send(leave);
            bob.send(join);
        } else {
            bob.send(join);
            alice.send(leave);
        }
        let seen = [(&alice, alice.messages(SETTLE)), (&bob, bob.messages(SETTLE))];
        let refused = refusal(&seen[1].1).is_some();
        let stored = bob.stored(channel, one)?;
        for (who, msgs) in &seen {
            let mut shown = before.clone();
            for m in msgs {
                if let ServerMsg::Reacted { message, emoji, uid, added, .. } = m
                    && *message == one
                {
                    reaction::apply(&mut shown, emoji, uid, *added, Some(&who.uid));
                }
            }
            ensure!(listed(&shown) == listed(&stored), "round {round}: showing {shown:?}, stored {stored:?}");
        }
        let there = stored.iter().find(|r| r.emoji == "🔥");
        ensure!(there.is_none() == refused, "round {round}: refused {refused}, stored {stored:?}");
        ensure!(there.is_none_or(|r| r.uids == [bob.uid.clone()]), "round {round}: only bob's is left");
        if !refused {
            joined += 1;
            bob.reacts(channel, one, "🔥", false)?;
        }
    }
    println!("ok: raced {ROUNDS} times: bob got there first {joined} times, and everyone agreed every time");

    deny(Permissions::NONE)?;
    bob.reacts(channel, one, "🎉", true)?;
    println!("ok: with the permission, bob adds a new one");
    Ok(())
}
