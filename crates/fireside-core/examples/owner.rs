//! End-to-end check of the server's owner against a running server that has none yet, run on the
//! machine the server is on: it sets the owner with the server's own command.
//!
//! ```text
//! cargo run -p fireside-core --example owner -- "<invite with &key=<admin key>>" <scratch dir> \
//!     <fireside-server binary> <its data directory>
//! ```
//!
//! Alice claims the server as its administrator, which doesn't make them its owner. The host makes
//! Bob the owner while everyone's connected, by UID: they edit the Admin role holding no roles,
//! and Alice is still refused. Bob hands the server to Alice and is locked out of the Admin role
//! straight away, and still is after connecting again.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::Path;
use std::process::Command as Process;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::{Command, CoreHandle, Event, ServerEvent, invite, store};
use fireside_proto::{AdminAction, ClientMsg, Permissions, Role, ServerMsg};

struct Client {
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    uid: String,
    roles: Vec<Role>,
    /// Owners announced while waiting for something else, oldest first.
    owners: RefCell<VecDeque<Option<String>>>,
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
            privilege_key: invite.privilege_key,
        });
        loop {
            match rx.recv_timeout(Duration::from_secs(15)).context("no welcome")? {
                Event::Server { event: ServerEvent::Connected { session, roles, users, .. }, .. } => {
                    let uid = users.iter().find(|u| u.session == session).context("not listed")?.uid.clone();
                    return Ok(Self { core, rx, uid, roles, owners: Default::default() });
                }
                Event::Server { event: ServerEvent::Rejected(r), .. } => bail!("rejected: {r}"),
                _ => {}
            }
        }
    }

    /// The next server message `pick` accepts, waiting up to `secs`.
    fn next<T>(&self, secs: u64, mut pick: impl FnMut(ServerMsg) -> Option<T>) -> Option<T> {
        let end = Instant::now() + Duration::from_secs(secs);
        while let Ok(event) = self.rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            if let Event::Server { event: ServerEvent::Message(msg), .. } = event
                && let Some(found) = pick(msg)
            {
                return Some(found);
            }
        }
        None
    }

    fn owner(&self, secs: u64) -> Option<Option<String>> {
        let earlier = self.owners.borrow_mut().pop_front();
        earlier.or_else(|| {
            self.next(secs, |m| match m {
                ServerMsg::ServerOwner { uid } => Some(uid),
                _ => None,
            })
        })
    }

    fn admin(&self, action: AdminAction) {
        self.core.send(Command::Send { server: 1, msg: ClientMsg::Admin(action) });
    }

    /// Renames the Admin role: whether the server took it.
    fn renames_admin(&self, name: &str) -> anyhow::Result<bool> {
        let admin = self.roles.iter().find(|r| r.permissions.has(Permissions::ADMINISTRATOR)).context("no Admin")?;
        self.admin(AdminAction::UpdateRole {
            role: admin.id,
            name: name.to_owned(),
            color: admin.color,
            permissions: admin.permissions,
            hoist: admin.hoist,
            mentionable: admin.mentionable,
            icon: admin.icon,
            color_end: admin.color_end,
        });
        self.next(5, |m| match m {
            ServerMsg::RolesUpdated(roles) if roles.iter().any(|r| r.name == name) => Some(true),
            ServerMsg::Error { message } => {
                println!("  refused: {message}");
                Some(false)
            }
            ServerMsg::ServerOwner { uid } => {
                self.owners.borrow_mut().push_back(uid);
                None
            }
            _ => None,
        })
        .context("no answer")
    }
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [link, dir, server, data] = args.as_slice() else {
        bail!("usage: owner <invite> <scratch dir> <fireside-server> <data dir>")
    };
    let dir = Path::new(dir);
    let alice = Client::start("alice", &dir.join("alice"), link)?;
    let plain = link.split("&key=").next().unwrap_or(link);
    let bob = Client::start("bob", &dir.join("bob"), plain)?;
    ensure!(alice.owner(1).is_none(), "a server nobody set an owner on named one");
    ensure!(!alice.renames_admin("Alice's")?, "an administrator edited the top role");

    let status = Process::new(server).args(["--data", data, "owner", "set", &bob.uid]).status()?;
    ensure!(status.success(), "owner set failed");
    // Counts before anyone is told.
    ensure!(bob.renames_admin("Bob's")?, "the owner couldn't edit the top role");
    ensure!(alice.owner(10) == Some(Some(bob.uid.clone())), "alice wasn't told of the owner");
    ensure!(bob.owner(10) == Some(Some(bob.uid.clone())), "bob wasn't told he's the owner");
    ensure!(!alice.renames_admin("Alice's")?, "an administrator edited the top role");

    bob.admin(AdminAction::TransferOwnership { uid: alice.uid.clone() });
    ensure!(bob.owner(5) == Some(Some(alice.uid.clone())), "ownership wasn't handed on");
    ensure!(!bob.renames_admin("Bob's again")?, "the old owner still edits the top role");
    ensure!(alice.renames_admin("Alice's")?, "the new owner can't edit the top role");
    drop(bob);
    let bob = Client::start("bob", &dir.join("bob"), plain)?;
    ensure!(bob.owner(5) == Some(Some(alice.uid.clone())), "not told who the owner is on connecting");
    ensure!(!bob.renames_admin("Bob's again")?, "the old owner is back after reconnecting");
    println!("all good");
    Ok(())
}
