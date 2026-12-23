//! End-to-end check of gradient role colours against a running server, in steps so that it can be
//! restarted between them:
//!
//! ```text
//! cargo run -p fireside-core --example role_gradients -- "<invite with &key=<admin key>>" <scratch dir> <step>
//! ```
//!
//! 1. `set`: Alice makes two roles and gives one a gradient, which Bob sees. Bob, with no roles,
//!    is refused, and so are a second colour without a first and one that isn't a colour.
//! 2. `kept` (after a restart): someone new finds the gradient. Alice renames the role, which
//!    leaves it, then moves it, gives it to Carol and changes its second colour.
//! 3. `cleared` (after another): the last one is there, and Alice takes it back to one colour,
//!    then to none.

use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::{Command, CoreHandle, Event, ServerEvent, invite, store};
use fireside_proto::{
    AdminAction, ClientMsg, NameColor, Permissions, Role, RoleColor, ServerMsg, UserInfo, role_color,
};

const FADING: &str = "Fading";
const PLAIN: &str = "Plain";
const PINK: RoleColor = 0xFF5FA2;
const CYAN: RoleColor = 0x35D0E8;
const GOLD: RoleColor = 0xFFC83D;

struct Client {
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    roles: Vec<Role>,
    users: Vec<UserInfo>,
}

impl Client {
    fn start(name: &str, dir: &Path, link: &str) -> anyhow::Result<Self> {
        let paths = store::Paths { dir: dir.join(name) };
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
                Event::Server { event: ServerEvent::Connected { roles, users, .. }, .. } => {
                    return Ok(Self { core, rx, roles, users });
                }
                Event::Server { event: ServerEvent::Rejected(r), .. } => bail!("rejected: {r}"),
                _ => {}
            }
        }
    }

    /// Follows the server until `done` says so, for at most ten seconds. A refusal is an error.
    fn until(&mut self, what: &str, mut done: impl FnMut(&Self, Option<&ServerMsg>) -> bool) -> anyhow::Result<()> {
        let end = Instant::now() + Duration::from_secs(10);
        let mut msg = None;
        while !done(self, msg.as_ref()) {
            let event = self.rx.recv_timeout(end.saturating_duration_since(Instant::now()));
            msg = None;
            let Event::Server { event: ServerEvent::Message(m), .. } =
                event.with_context(|| format!("{what}: never happened"))?
            else {
                continue;
            };
            match &m {
                ServerMsg::RolesUpdated(roles) => self.roles.clone_from(roles),
                ServerMsg::UserJoined(user) => self.users.push(user.clone()),
                ServerMsg::UserUpdated(user) => {
                    self.users.retain(|u| u.session != user.session);
                    self.users.push(user.clone());
                }
                ServerMsg::Error { message } => bail!("{what}: refused: {message}"),
                _ => {}
            }
            msg = Some(m);
        }
        println!("  {what}");
        Ok(())
    }

    fn admin(&self, action: AdminAction) {
        self.core.send(Command::Send { server: 1, msg: ClientMsg::Admin(action) });
    }

    fn role(&self, name: &str) -> Option<&Role> {
        self.roles.iter().find(|r| r.name == name)
    }

    fn look(&self, role: &str) -> Option<NameColor> {
        self.role(role)?.name_color()
    }

    /// How `name`'s name is coloured.
    fn sees(&self, name: &str) -> Option<NameColor> {
        role_color::display_color(&self.roles, &self.users.iter().find(|u| u.nickname == name)?.roles)
    }

    fn create(&mut self, name: &str) -> anyhow::Result<()> {
        self.admin(AdminAction::CreateRole {
            name: name.into(),
            color: None,
            permissions: Permissions::NONE,
            hoist: false,
            mentionable: false,
        });
        self.until(&format!("the {name} role is made"), |c, _| c.role(name).is_some())
    }

    /// Saves `role` with `change` made to it, until the server says that's over.
    fn save(&mut self, role: &str, change: impl FnOnce(&mut Role)) -> anyhow::Result<()> {
        let mut role = self.role(role).context("no such role")?.clone();
        change(&mut role);
        let id = role.id;
        self.admin(AdminAction::UpdateRole {
            role: id,
            name: role.name.clone(),
            color: role.color,
            permissions: role.permissions,
            hoist: role.hoist,
            mentionable: role.mentionable,
            icon: role.icon,
            color_end: role.color_end,
        });
        self.until(
            &format!("the server is done with {}: {:06X?} {:06X?}", role.name, role.color, role.color_end),
            |_, m| matches!(m, Some(ServerMsg::RoleUpdateDone { role }) if *role == id),
        )
    }

    fn set(&mut self, role: &str, color: Option<RoleColor>, end: Option<RoleColor>) -> anyhow::Result<()> {
        self.save(role, |r| (r.color, r.color_end) = (color, end))
    }

    fn refused(&mut self, role: &str, color: Option<RoleColor>, end: Option<RoleColor>) -> anyhow::Result<()> {
        let before = self.look(role);
        let Err(why) = self.set(role, color, end) else { bail!("{color:?} to {end:?} wasn't refused") };
        println!("  {why}");
        self.until("and that's over", |_, m| matches!(m, Some(ServerMsg::RoleUpdateDone { .. })))?;
        ensure!(self.look(role) == before, "changed all the same");
        Ok(())
    }
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [link, dir, step] = args.as_slice() else {
        bail!("usage: role_gradients <invite> <scratch dir> set|kept|cleared")
    };
    let dir = Path::new(dir);
    let plain = link.split("&key=").next().unwrap_or(link);
    let mut alice = Client::start("alice", dir, link)?;
    let fading = Some(NameColor::Gradient(PINK, CYAN));
    match step.as_str() {
        "set" => {
            let mut bob = Client::start("bob", dir, plain)?;
            alice.create(FADING)?;
            alice.create(PLAIN)?;
            alice.set(FADING, Some(PINK), Some(CYAN))?;
            alice.set(PLAIN, Some(GOLD), None)?;
            bob.until("bob sees both", |c, _| {
                c.look(FADING) == fading && c.look(PLAIN) == Some(NameColor::Solid(GOLD))
            })?;
            bob.refused(FADING, Some(GOLD), Some(CYAN))?;
            alice.refused(PLAIN, None, Some(CYAN))?;
            alice.refused(PLAIN, Some(GOLD), Some(0x0100_0000))?;
        }
        "kept" => {
            let mut carol = Client::start("carol", dir, plain)?;
            ensure!(carol.look(FADING) == fading, "it didn't outlive the restart");
            alice.save(FADING, |r| r.hoist = true)?;
            carol.until("shown separately, and still a gradient", |c, _| {
                c.role(FADING).is_some_and(|r| r.hoist && r.name_color() == fading)
            })?;
            let id = |name| carol.role(name).map(|r| r.id).context("no such role");
            let (fading_id, plain_id) = (id(FADING)?, id(PLAIN)?);
            alice.until("alice sees carol", |c, _| c.users.iter().any(|u| u.nickname == "carol"))?;
            let uid = alice.users.iter().find(|u| u.nickname == "carol").context("no carol")?.uid.clone();
            for role in [fading_id, plain_id] {
                alice.admin(AdminAction::SetMemberRole { uid: uid.clone(), role, granted: true });
            }
            carol.until("carol has both roles", |c, _| {
                c.users.iter().any(|u| u.nickname == "carol" && u.roles.len() == 2)
            })?;
            let place = |c: &Client, name| c.role(name).map(|r| r.position).context("no such role");
            let (at, other) = (place(&carol, FADING)?, place(&carol, PLAIN)?);
            let solid = Some(NameColor::Solid(GOLD));
            let (higher, lower) = if at > other { (fading, solid) } else { (solid, fading) };
            ensure!(carol.sees("carol") == higher, "the higher role decides");
            alice.admin(AdminAction::MoveRole { role: fading_id, position: other });
            carol.until("the other one does once they're swapped", |c, _| c.sees("carol") == lower)?;
            alice.set(FADING, Some(PINK), Some(GOLD))?;
        }
        "cleared" => {
            ensure!(alice.look(FADING) == Some(NameColor::Gradient(PINK, GOLD)), "the change is gone");
            alice.set(FADING, Some(PINK), None)?;
            ensure!(alice.look(FADING) == Some(NameColor::Solid(PINK)), "still a gradient");
            alice.set(FADING, None, None)?;
            ensure!(alice.look(FADING).is_none(), "still coloured");
        }
        other => bail!("no step called {other}"),
    }
    println!("{step}: all good");
    Ok(())
}
