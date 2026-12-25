//! End-to-end check of the audit log, against a server it starts itself on free ports of this
//! machine:
//!
//! ```text
//! cargo run -p fireside-core --example audit -- <fireside-server binary> <empty scratch dir>
//! ```
//!
//! Misty is the administrator, Oak gets a role that may only read the log, and Ash may not.

use std::net::{TcpListener, UdpSocket};
use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::{Command, CoreHandle, Event, ServerEvent};
use fireside_proto::audit::{self, AuditEntry, AuditField, AuditFilter, AuditKind};
use fireside_proto::{
    AdminAction, Channel, ChannelKind, ClientMsg, EVERYONE_ROLE, Permissions, RoleId, ServerMsg, SessionId,
};

mod support;
use support::Server;

/// One on free ports.
fn server(binary: &str, dir: &Path) -> anyhow::Result<(Server, u16)> {
    let port = UdpSocket::bind("127.0.0.1:0")?.local_addr()?.port();
    let free = || anyhow::Ok(TcpListener::bind("127.0.0.1:0")?.local_addr()?.port());
    let (irc, tls) = (free()?, free()?);
    let config = support::config_for("Audit", port, irc, tls);
    let mut server = Server::with_config(Path::new(binary), dir, irc, &config)?;
    server.start()?;
    Ok((server, port))
}

/// Signs in over IRC as `uid`, sends `lines` and waits for the answer to a last PING, so the server
/// has handled them.
fn over_irc(server: &Server, uid: &str, lines: &[&str]) -> anyhow::Result<()> {
    let mut irc = server.irc(uid, "")?;
    irc.until(" 001 ")?;
    for line in lines {
        irc.line(line)?;
    }
    irc.line("PING :handled")?;
    irc.until("handled")?;
    Ok(())
}

struct Client {
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    uid: String,
    session: SessionId,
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
                Event::Server { event: ServerEvent::Connected { session, version, channels, .. }, .. } => {
                    ensure!(version >= audit::SINCE, "the server speaks v{version}, from before the audit log");
                    return Ok(Self { core, rx, uid, session, channels });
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

    /// The next entry it's told of as it happens.
    fn logged(&self, kind: AuditKind) -> anyhow::Result<AuditEntry> {
        let entry = self.next(kind.key(), |m| match m {
            ServerMsg::AuditLogged(e) => Some(e.clone()),
            _ => None,
        })?;
        ensure!(entry.kind == kind, "expected {kind:?}: {entry:?}");
        Ok(entry)
    }

    fn page(&self, before: Option<i64>, filter: AuditFilter) -> anyhow::Result<(Vec<AuditEntry>, Option<i64>)> {
        self.send(ClientMsg::FetchAuditLog { before, filter });
        self.next("a page", |m| match m {
            ServerMsg::AuditLog { before: b, filter: f, entries, next } if (*b, *f) == (before, filter) => {
                Some((entries.clone(), *next))
            }
            _ => None,
        })
    }

    fn whole_log(&self, filter: AuditFilter) -> anyhow::Result<Vec<AuditEntry>> {
        let (mut all, mut next) = self.page(None, filter)?;
        while next.is_some() {
            let (entries, more) = self.page(next, filter)?;
            all.extend(entries);
            next = more;
        }
        Ok(all)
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
    let [binary, dir] = args.as_slice() else { bail!("usage: audit <fireside-server> <empty scratch dir>") };
    let dir = Path::new(dir);
    let (mut server, port) = server(binary, dir)?;
    let key = server.admin_key()?;
    let misty = Client::connect("misty", dir, port, Some(&key))?;
    let oak = Client::connect("oak", dir, port, None)?;
    let ash = Client::connect("ash", dir, port, None)?;

    println!("the log needs its permission");
    let refused = ash.page(None, AuditFilter::All).err().context("ash read it")?.to_string();
    ensure!(refused.contains("View audit log"), "{refused}");
    let role = give_role(&misty, &oak, "Auditors", Permissions::VIEW_AUDIT_LOG)?;
    ensure!(oak.page(None, AuditFilter::All)? == (vec![], None), "roles aren't logged, so nothing is yet");

    println!("whoever may read it hears of changes as they happen, hidden channels included");
    misty.admin(AdminAction::CreateChannel { name: "plans".into(), kind: ChannelKind::Text, category: None });
    let made = oak.logged(AuditKind::ChannelCreated)?;
    ensure!(made.by.id == misty.uid && made.by.name == "misty" && made.target.name == "plans", "{made:?}");
    ensure!(made.channel == Some(ChannelKind::Text) && made.at > 0, "{made:?}");
    let channel = made.target.id.parse()?;
    let view = Permissions::VIEW_CHANNELS;
    misty.admin(AdminAction::SetChannelOverwrite {
        channel,
        role: EVERYONE_ROLE,
        change: view,
        allow: Permissions::NONE,
        deny: view,
    });
    let hidden = oak.logged(AuditKind::ChannelPermissions)?;
    let [change] = hidden.changes.as_slice() else { bail!("{hidden:?}") };
    ensure!((change.permission, change.old.as_str(), change.new.as_str()) == (view, audit::INHERIT, audit::DENY));
    let general = misty.channels.iter().find(|c| c.kind == ChannelKind::Text).context("no text channel")?;
    let rename = |channel, name: String, topic: &str| AdminAction::UpdateChannel {
        channel,
        name,
        voice: general.voice,
        topic: topic.into(),
        slow_mode_secs: 0,
    };
    misty.admin(rename(channel, "secret plans".into(), "World peace"));
    let edited = oak.logged(AuditKind::ChannelUpdated)?;
    let fields: Vec<_> = edited.changes.iter().map(|c| (c.field, c.old.as_str(), c.new.as_str())).collect();
    ensure!(
        fields == [(AuditField::Name, "plans", "secret plans"), (AuditField::Topic, "", "World peace")],
        "{fields:?}"
    );
    misty.admin(AdminAction::DeleteChannel { channel });
    ensure!(oak.logged(AuditKind::ChannelDeleted)?.target.name == "secret plans");

    println!("kicks, bans and what's done over IRC are in it");
    misty.admin(AdminAction::Kick { session: ash.session, reason: "calm down".into() });
    let kick = oak.logged(AuditKind::Kick)?;
    ensure!(kick.target.id == ash.uid && kick.target.name == "ash" && kick.reason == "calm down", "{kick:?}");
    let ban = format!("MODE #general +b *!*@{} :spam", ash.uid);
    let unban = format!("MODE #general -b *!*@{}", ash.uid);
    over_irc(&server, &misty.uid, &["TOPIC #general :Hello from IRC", &ban, &unban])?;
    ensure!(oak.logged(AuditKind::ChannelUpdated)?.changes[0].new == "Hello from IRC");
    let ban = oak.logged(AuditKind::Ban)?;
    ensure!(ban.reason == "spam" && ban.by.id == misty.uid && ban.target.id == ash.uid, "{ban:?}");
    ensure!(oak.logged(AuditKind::Unban)?.target.id == ash.uid);

    println!("it pages, filters and outlasts a restart");
    const RENAMES: usize = audit::PAGE + 10;
    for i in 0..RENAMES {
        misty.admin(rename(general.id, format!("general-{i}"), "Hello from IRC"));
        oak.logged(AuditKind::ChannelUpdated)?;
    }
    let all = oak.whole_log(AuditFilter::All)?;
    ensure!(all.len() == RENAMES + 8 && all.is_sorted_by(|a, b| a.id > b.id), "{} entries", all.len());
    let members: Vec<_> = oak.whole_log(AuditFilter::Members)?.iter().map(|e| e.kind).collect();
    ensure!(members == [AuditKind::Unban, AuditKind::Ban, AuditKind::Kick], "{members:?}");
    ensure!(oak.whole_log(AuditFilter::Channels)?.len() == RENAMES + 5);
    server.stop();
    server.start()?;
    let oak = Client::connect("oak", dir, port, None)?;
    let misty = Client::connect("misty", dir, port, None)?;
    ensure!(oak.whole_log(AuditFilter::All)? == all, "the restart changed it");

    println!("without the permission, no more of it");
    misty.admin(AdminAction::SetMemberRole { uid: oak.uid.clone(), role, granted: false });
    oak.next("losing the role", |m| matches!(m, ServerMsg::UserUpdated(u) if u.roles.is_empty()).then_some(()))?;
    misty.admin(AdminAction::CreateCategory { name: "Archive".into() });
    misty.logged(AuditKind::CategoryCreated)?;
    // Whatever was sent to oak for that comes before the answer to this.
    oak.send(ClientMsg::FetchAuditLog { before: None, filter: AuditFilter::All });
    let answer = oak.next("a refusal", |m| match m {
        ServerMsg::AuditLogged(_) | ServerMsg::AuditLog { .. } => Some(None),
        ServerMsg::Error { message } => Some(Some(message.clone())),
        _ => None,
    })?;
    ensure!(answer.is_some_and(|why| why.contains("View audit log")), "oak still gets the log");
    println!("all good");
    Ok(())
}
