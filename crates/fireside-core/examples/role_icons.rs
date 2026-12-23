//! End-to-end check of role icons against a running server, in steps so that it can be restarted
//! between them:
//!
//! ```text
//! cargo run -p fireside-core --example role_icons -- "<invite with &key=<admin key>>" <scratch dir> <step>
//! ```
//!
//! 1. `set`: Alice adds an emoji and gives one role it and another a picture of its own, which
//!    Bob is told of and sent. Bob, with no roles, is refused, and so is an emoji that isn't there.
//! 2. `kept` (after a restart): someone new finds both icons and gets the picture. Alice renames
//!    the emoji, which changes nothing, then deletes it, and only its role loses its icon.
//! 3. `gone` (after another): it still has none, and the other still has its picture.

use std::path::Path;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use fireside_core::{Command, CoreHandle, Event, ServerEvent, invite, store};
use fireside_proto::{AdminAction, ClientMsg, ImageHash, Permissions, Role, RoleIcon, ServerInfo, ServerMsg};

/// The roles the check makes.
const BY_EMOJI: &str = "By emoji";
const BY_PICTURE: &str = "By picture";

/// Two pictures a pixel across: a PNG for the emoji and a GIF for the uploaded icon.
const PNG: &[u8] = b"\
    \x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x01\x00\x00\
    \x00\x01\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\x0d\x49\x44\x41\x54\x78\x9c\x63\
    \xf8\xdf\xa0\xf0\x1f\x00\x06\xc0\x02\x9f\x10\x37\xd4\xe2\x00\x00\x00\x00\x49\x45\x4e\x44\
    \xae\x42\x60\x82";
const GIF: &[u8] = b"GIF89a\x01\0\x01\0\x80\0\0\xff\x80\0\0\0\0,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";

struct Client {
    core: CoreHandle,
    rx: mpsc::Receiver<Event>,
    info: ServerInfo,
    roles: Vec<Role>,
    /// Pictures handed over so far.
    pictures: Vec<ImageHash>,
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
        let mut pictures = Vec::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(15)).context("no welcome")? {
                Event::Server { event: ServerEvent::Connected { info, roles, .. }, .. } => {
                    return Ok(Self { core, rx, info, roles, pictures });
                }
                Event::Server { event: ServerEvent::Rejected(r), .. } => bail!("rejected: {r}"),
                Event::ImageReady { hash, .. } => pictures.push(hash),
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
            match event.with_context(|| format!("{what}: never happened"))? {
                Event::ImageReady { hash, .. } => self.pictures.push(hash),
                Event::Server { event: ServerEvent::Message(m), .. } => {
                    match &m {
                        ServerMsg::RolesUpdated(roles) => self.roles.clone_from(roles),
                        ServerMsg::ServerUpdated(info) => self.info.clone_from(info),
                        ServerMsg::Error { message } => bail!("{what}: refused: {message}"),
                        _ => {}
                    }
                    msg = Some(m);
                }
                _ => {}
            }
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

    fn icon(&self, role: &str) -> Option<RoleIcon> {
        self.role(role)?.icon
    }

    fn emoji(&self) -> Option<RoleIcon> {
        self.info.emoji.first().map(|e| RoleIcon::Emoji(e.id))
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

    /// Asks for `icon` on `role`, until the server says that's over.
    fn set(&mut self, role: &str, icon: Option<RoleIcon>) -> anyhow::Result<()> {
        let role = self.role(role).context("no such role")?.clone();
        self.admin(AdminAction::UpdateRole {
            role: role.id,
            name: role.name,
            color: role.color,
            permissions: role.permissions,
            hoist: role.hoist,
            mentionable: role.mentionable,
            icon,
            color_end: role.color_end,
        });
        self.until(
            &format!("the server is done with {icon:?}"),
            |_, m| matches!(m, Some(ServerMsg::RoleUpdateDone { role: id }) if *id == role.id),
        )
    }

    fn refused(&mut self, role: &str, icon: RoleIcon) -> anyhow::Result<()> {
        let before = self.icon(role);
        let Err(why) = self.set(role, Some(icon)) else { bail!("{icon:?} on {role} wasn't refused") };
        println!("  {why}");
        self.until("and that's over", |_, m| matches!(m, Some(ServerMsg::RoleUpdateDone { .. })))?;
        ensure!(self.icon(role) == before, "changed all the same");
        Ok(())
    }
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [link, dir, step] = args.as_slice() else { bail!("usage: role_icons <invite> <scratch dir> set|kept|gone") };
    let dir = Path::new(dir);
    let plain = link.split("&key=").next().unwrap_or(link);
    let uploaded = fireside_proto::image::validate(GIF).map_err(anyhow::Error::msg)?;
    let picture = Some(RoleIcon::Image(uploaded));
    let mut alice = Client::start("alice", dir, link)?;
    match step.as_str() {
        "set" => {
            let mut bob = Client::start("bob", dir, plain)?;
            let image = fireside_proto::image::validate(PNG).map_err(anyhow::Error::msg)?;
            alice.core.send(Command::StoreImage(PNG.to_vec()));
            alice.admin(AdminAction::AddEmoji { name: "badge".into(), image });
            alice.until("the emoji is there", |c, _| c.emoji().is_some())?;
            alice.create(BY_EMOJI)?;
            alice.create(BY_PICTURE)?;
            let emoji = alice.emoji();
            alice.set(BY_EMOJI, emoji)?;
            alice.core.send(Command::StoreImage(GIF.to_vec()));
            alice.set(BY_PICTURE, picture)?;
            ensure!(alice.icon(BY_EMOJI) == emoji && alice.icon(BY_PICTURE) == picture, "not what was set");
            bob.until("bob sees both, picture included", |c, _| {
                c.icon(BY_EMOJI) == emoji && c.icon(BY_PICTURE) == picture && c.pictures.contains(&uploaded)
            })?;
            bob.refused(BY_EMOJI, RoleIcon::Image(uploaded))?;
            alice.refused(BY_EMOJI, RoleIcon::Emoji(999))?;
        }
        "kept" => {
            let mut carol = Client::start("carol", dir, plain)?;
            let emoji = alice.emoji();
            ensure!(emoji.is_some() && carol.icon(BY_EMOJI) == emoji, "the emoji didn't outlive the restart");
            ensure!(carol.icon(BY_PICTURE) == picture, "the picture didn't outlive the restart");
            carol.until("carol gets the picture", |c, _| c.pictures.contains(&uploaded))?;
            alice.admin(AdminAction::RenameEmoji { from: "badge".into(), to: "crest".into() });
            carol.until("the emoji has another name", |c, _| c.info.emoji.iter().any(|e| e.name == "crest"))?;
            ensure!(carol.icon(BY_EMOJI) == emoji, "a new name lost the icon");
            alice.admin(AdminAction::DeleteEmoji { name: "crest".into() });
            carol.until("its role has no icon once it's deleted", |c, _| c.icon(BY_EMOJI).is_none())?;
            ensure!(carol.icon(BY_PICTURE) == picture, "the other role lost its icon too");
        }
        "gone" => {
            ensure!(alice.role(BY_EMOJI).is_some() && alice.icon(BY_EMOJI).is_none(), "the deleted emoji is back");
            ensure!(alice.icon(BY_PICTURE) == picture, "the picture is gone");
            alice.set(BY_PICTURE, None)?;
            ensure!(alice.icon(BY_PICTURE).is_none(), "still there after it was removed");
        }
        other => bail!("no step called {other}"),
    }
    println!("{step}: all good");
    Ok(())
}
