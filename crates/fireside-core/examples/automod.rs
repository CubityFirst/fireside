//! End-to-end check of AutoMod, against a server it starts itself on free ports of this machine:
//!
//! ```text
//! cargo run -p fireside-core --example automod -- <fireside-server binary> <empty scratch dir>
//! ```
//!
//! Misty is the administrator, Oak gets a role that may only delete messages, and Ash and Fern have
//! none. Ash writes what's held, and Fern is anyone else.

use std::net::{TcpListener, UdpSocket};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::{Command, CoreHandle, Event, ServerEvent};
use fireside_proto::audit::{AuditFilter, AuditKind};
use fireside_proto::automod::{self, HeldMessage, HeldOutcome, HeldReview};
use fireside_proto::{
    AdminAction, Channel, ChannelId, ChannelKind, ClientMsg, MessageId, Permissions, RoleId, ServerMsg, TextMessage,
};

mod support;
use support::Server;

/// One on free ports.
fn server(binary: &str, dir: &Path) -> anyhow::Result<(Server, u16)> {
    let port = UdpSocket::bind("127.0.0.1:0")?.local_addr()?.port();
    let free = || anyhow::Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port());
    let (irc, tls) = (free()?, free()?);
    let config = support::config_for("AutoMod", port, irc, tls);
    let mut server = Server::with_config(Path::new(binary), dir, irc, &config)?;
    server.start()?;
    Ok((server, port))
}

struct Client {
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    uid: String,
    channels: Vec<Channel>,
}

impl Client {
    fn connect(name: &str, dir: &Path, port: u16, key: Option<&str>) -> anyhow::Result<Self> {
        let (core, rx, uid) = support::client(name, &dir.join(name))?;
        core.send(Command::Connect {
            server: 1,
            address: format!("127.0.0.1:{port}"),
            fingerprint: None,
            privilege_key: key.map(str::to_owned),
        });
        loop {
            match rx.recv_timeout(Duration::from_secs(15)).context("no welcome")? {
                Event::Server { event: ServerEvent::Connected { version, channels, .. }, .. } => {
                    ensure!(version >= automod::SINCE, "the server speaks v{version}, from before AutoMod");
                    return Ok(Self { core, rx, uid, channels });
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

    /// The first message `pick` accepts, waiting up to ten seconds. Earlier ones are dropped.
    fn next<T>(&self, what: &str, mut pick: impl FnMut(&ServerMsg) -> Option<T>) -> anyhow::Result<T> {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            let event = self.rx.recv_timeout(left).with_context(|| format!("never heard: {what}"))?;
            if let Event::Server { event: ServerEvent::Message(msg), .. } = event {
                if let Some(found) = pick(&msg) {
                    return Ok(found);
                }
                if let ServerMsg::Error { message } = msg {
                    bail!("waiting for {what}: {message}");
                }
            }
        }
    }

    fn says(&self, channel: ChannelId, body: &str) {
        self.send(ClientMsg::SendText {
            channel,
            body: body.into(),
            pings: Vec::new(),
            role_pings: Vec::new(),
            reply_to: None,
            attachments: Vec::new(),
        });
    }

    /// The next message in a channel. Fails if it's told of a held one first.
    fn hears(&self) -> anyhow::Result<TextMessage> {
        self.next("a message", |m| match m {
            ServerMsg::Text(m) => Some(Ok(m.clone())),
            ServerMsg::MessageHeld(h) => Some(Err(anyhow::anyhow!("held: {h:?}"))),
            ServerMsg::HeldReviewed(r) => Some(Err(anyhow::anyhow!("decided: {r:?}"))),
            _ => None,
        })?
    }

    fn held(&self) -> anyhow::Result<HeldMessage> {
        self.next("a held message", |m| match m {
            ServerMsg::MessageHeld(h) => Some(Ok(h.clone())),
            ServerMsg::Text(m) => Some(Err(anyhow::anyhow!("sent to everyone: {m:?}"))),
            _ => None,
        })?
    }

    fn reviewed(&self) -> anyhow::Result<HeldReview> {
        self.next("a decision", |m| match m {
            ServerMsg::HeldReviewed(r) => Some(r.clone()),
            _ => None,
        })
    }

    /// Everything waiting that it may see.
    fn waiting(&self) -> anyhow::Result<Vec<HeldMessage>> {
        self.send(ClientMsg::FetchHeld);
        self.next("what's waiting", |m| match m {
            ServerMsg::HeldMessages(list) => Some(list.clone()),
            _ => None,
        })
    }

    fn history(&self, channel: ChannelId) -> anyhow::Result<Vec<MessageId>> {
        self.send(ClientMsg::FetchHistory { channel });
        self.next("history", |m| match m {
            ServerMsg::History { channel: c, messages } if *c == channel => {
                Some(messages.iter().map(|m| m.id).collect())
            }
            _ => None,
        })
    }

    fn refused(&self) -> anyhow::Result<String> {
        self.next("a refusal", |m| match m {
            ServerMsg::Error { message } => Some(message.clone()),
            _ => None,
        })
    }
}

/// Has `admin` make a role with `permissions` and give it to `to`.
fn give_role(admin: &Client, to: &Client, name: &str, permissions: Permissions) -> anyhow::Result<RoleId> {
    admin.admin(AdminAction::CreateRole {
        name: name.into(),
        color: None,
        permissions,
        hoist: false,
        mentionable: false,
    });
    let role = admin.next("the new role", |m| match m {
        ServerMsg::RolesUpdated(roles) => roles.iter().find(|r| r.name == name).map(|r| r.id),
        _ => None,
    })?;
    admin.admin(AdminAction::SetMemberRole { uid: to.uid.clone(), role, granted: true });
    to.next("the role", |m| matches!(m, ServerMsg::UserUpdated(u) if u.roles.contains(&role)).then_some(()))?;
    Ok(role)
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [binary, dir] = args.as_slice() else { bail!("usage: automod <fireside-server> <empty scratch dir>") };
    let dir = Path::new(dir);
    let (mut server, port) = server(binary, dir)?;
    let key = server.admin_key()?;
    let misty = Client::connect("misty", dir, port, Some(&key))?;
    let oak = Client::connect("oak", dir, port, None)?;
    let ash = Client::connect("ash", dir, port, None)?;
    let fern = Client::connect("fern", dir, port, None)?;
    let general = misty.channels.iter().find(|c| c.kind == ChannelKind::Text).context("no text channel")?.id;

    println!("the list takes Edit server");
    let change = |add: &[&str]| AdminAction::ChangeAutomodWords {
        add: add.iter().map(|w| w.to_string()).collect(),
        remove: Vec::new(),
    };
    ash.admin(change(&["hello"]));
    ash.refused()?;
    misty.admin(change(&["Bad*", "free money"]));
    let words = misty.next("the list", |m| match m {
        ServerMsg::AutomodWords(words) => Some(words.clone()),
        _ => None,
    })?;
    ensure!(words == ["bad*", "free money"], "{words:?}");

    println!("a new moderator is told to look again, and sees what was waiting");
    ash.says(general, "one badly put");
    let first = ash.held()?;
    ensure!(first.words.is_empty(), "its author isn't told the word: {first:?}");
    ensure!(misty.held()?.words == ["bad*"]);
    ensure!(oak.waiting()?.is_empty(), "oak isn't a moderator yet");
    give_role(&misty, &oak, "Moderators", Permissions::DELETE_MESSAGES)?;
    oak.next("the channels again", |m| matches!(m, ServerMsg::ChannelsUpdated(_)).then_some(()))?;
    let waiting = oak.waiting()?;
    ensure!(waiting.len() == 1 && waiting[0].message.id == first.message.id, "{waiting:?}");

    println!("approved, it's where it was meant to be");
    ash.says(general, "two");
    let second = misty.hears()?;
    ensure!(oak.hears()?.id == second.id);
    ensure!(fern.hears()?.id == second.id, "all Fern is told of");
    ensure!(fern.waiting()?.is_empty() && fern.history(general)? == [second.id]);
    ensure!(misty.history(general)? == [second.id], "the held one isn't in history");
    oak.send(ClientMsg::ReviewHeld { message: first.message.id, approve: true });
    let text = fern.hears()?;
    ensure!(text.id == first.message.id && text.body == "one badly put", "{text:?}");
    for c in [&misty, &oak, &ash] {
        ensure!(c.reviewed()?.outcome == HeldOutcome::Approved);
        let text = c.next("the approved message", |m| match m {
            ServerMsg::Text(m) if m.id == first.message.id => Some(m.clone()),
            _ => None,
        })?;
        ensure!(text.sent_at == first.message.sent_at && text.body == "one badly put", "{text:?}");
    }
    for c in [&ash, &fern] {
        ensure!(c.history(general)? == [first.message.id, second.id], "it comes before the one sent after it");
    }

    println!("declined, nobody ever sees it, and it waits through a restart until then");
    ash.says(general, "FREE   **money**");
    let third = ash.held()?;
    ensure!(oak.held()?.words == ["free money"]);
    server.stop();
    server.start()?;
    let misty = Client::connect("misty", dir, port, None)?;
    let oak = Client::connect("oak", dir, port, None)?;
    let ash = Client::connect("ash", dir, port, None)?;
    let fern = Client::connect("fern", dir, port, None)?;
    ensure!(oak.waiting()?.iter().map(|h| h.message.id).eq([third.message.id]), "lost in the restart");
    for c in [&ash, &fern] {
        c.send(ClientMsg::ReviewHeld { message: third.message.id, approve: true });
        c.refused()?;
    }
    oak.send(ClientMsg::ReviewHeld { message: third.message.id, approve: false });
    ensure!(ash.reviewed()?.outcome == HeldOutcome::Declined);
    ensure!(misty.waiting()?.is_empty() && misty.history(general)?.len() == 2);

    println!("an author can take one back, and moderators aren't held up");
    ash.says(general, "bad again");
    let fourth = ash.held()?.message.id;
    ash.send(ClientMsg::ReviewHeld { message: fourth, approve: false });
    ensure!(ash.reviewed()?.outcome == HeldOutcome::Removed);
    oak.says(general, "that was bad");
    for c in [&ash, &fern] {
        // The first Fern hears since the restart: nothing of the ones declined and taken back.
        let said = c.hears()?;
        ensure!(said.body == "that was bad" && said.id > fourth, "{said:?}");
    }
    ensure!(fern.history(general)?.len() == 3, "only what was approved or never held");

    println!("the audit log has its history");
    ash.send(ClientMsg::FetchAuditLog { before: None, filter: AuditFilter::Automod });
    ash.refused()?;
    misty.send(ClientMsg::FetchAuditLog { before: None, filter: AuditFilter::Automod });
    let history = misty.next("the history", |m| match m {
        ServerMsg::AuditLog { entries, .. } => Some(entries.clone()),
        _ => None,
    })?;
    let what: Vec<_> = history.iter().map(|e| (e.kind, e.by.name.as_str(), e.target.name.as_str())).collect();
    ensure!(
        what == [
            (AuditKind::HeldWithdrawn, "ash", "ash"),
            (AuditKind::HeldDeclined, "oak", "ash"),
            (AuditKind::HeldApproved, "oak", "ash"),
            (AuditKind::AutomodWords, "misty", ""),
        ],
        "{what:?}"
    );
    ensure!(history[1].place.as_ref().is_some_and(|p| p.id == general.to_string()), "{:?}", history[1]);
    println!("all good");
    Ok(())
}
