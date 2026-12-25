//! The server's owner (see [`fireside_proto::perms`]): one identity, by UID, who may edit every
//! role whatever roles they hold.
//!
//! Whoever runs the server picks them on the host with `fireside-server owner set <UID>`, which
//! also replaces them (say, when they've lost their identity). The owner can hand it on from the
//! app. Nobody becomes the owner any other way.
//!
//! It's kept in the `server_owner` table, apart from members and roles, so it outlasts both.
//! [`Ctx::is_owner`] is the one check for anything only the owner may do. It reads the database
//! each time, so a change on the host counts from the next request on, for every session.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use clap::Subcommand;
use fireside_identity::Uid;
use fireside_proto::ServerMsg;

use crate::Ctx;
use crate::db::Db;

/// How often a running server looks for a change made on the host, to tell clients about it.
pub const WATCH_EVERY: Duration = Duration::from_secs(5);

#[derive(Subcommand)]
pub enum OwnerAction {
    /// Show who owns the server.
    Show,
    /// Make this identity the owner, replacing any other.
    Set {
        /// Their UID: "Copy identity UID" in their right-click menu in the app. Not a nickname,
        /// which anyone can use.
        // UIDs can start with a dash.
        #[arg(allow_hyphen_values = true)]
        uid: String,
        /// Accept someone who hasn't connected to this server yet. Check the UID: nothing else can.
        #[arg(long)]
        in_advance: bool,
    },
    /// Leave the server without an owner.
    Clear,
}

impl Db {
    /// The owner's UID, if the server has one.
    pub async fn owner(&self) -> anyhow::Result<Option<String>> {
        let row: Option<(String,)> =
            sqlx::query_as("SELECT uid FROM server_owner WHERE id = 1").fetch_optional(&self.pool).await?;
        Ok(row.map(|(uid,)| uid))
    }

    /// Makes `uid` the owner, or nobody. For the host only.
    pub(crate) async fn set_owner(&self, uid: Option<&str>) -> anyhow::Result<()> {
        let query = match uid {
            Some(uid) => sqlx::query("INSERT OR REPLACE INTO server_owner (id, uid) VALUES (1, ?)").bind(uid),
            None => sqlx::query("DELETE FROM server_owner"),
        };
        query.execute(&self.pool).await?;
        Ok(())
    }

    /// Hands ownership from `from` to `to`. False if `from` isn't the owner (any more).
    pub async fn transfer_owner(&self, from: &str, to: &str) -> anyhow::Result<bool> {
        let done = sqlx::query("UPDATE server_owner SET uid = ? WHERE uid = ?")
            .bind(to)
            .bind(from)
            .execute(&self.pool)
            .await?;
        Ok(done.rows_affected() > 0)
    }
}

impl Ctx {
    /// Does the identity `uid` own this server right now? The check for anything only the owner
    /// may do; never go by a role, a role's name or what a client says.
    pub async fn is_owner(&self, uid: &str) -> anyhow::Result<bool> {
        Ok(self.db.owner().await?.is_some_and(|owner| owner == uid))
    }

    /// Tells every session who the owner is, if that has changed, and returns them. Call with
    /// `role_lock` held: whenever it's free, every session has been told what `announced_owner`
    /// says.
    pub async fn announce_owner(&self) -> anyhow::Result<Option<String>> {
        let uid = self.db.owner().await?;
        let was = std::mem::replace(&mut *self.announced_owner.lock().unwrap(), uid.clone());
        if was != uid {
            let name = |uid: &Option<String>| uid.clone().unwrap_or_else(|| "nobody".to_owned());
            tracing::info!("the server's owner is now {} (was {})", name(&uid), name(&was));
            self.hub.broadcast(&ServerMsg::ServerOwner { uid: uid.clone() }, None);
        }
        Ok(uid)
    }
}

/// Tells clients when the owner is changed on the host.
pub async fn watch(ctx: Arc<Ctx>) {
    loop {
        tokio::time::sleep(WATCH_EVERY).await;
        let _guard = ctx.role_lock.lock().await;
        if let Err(e) = ctx.announce_owner().await {
            tracing::warn!("couldn't check who the server's owner is: {e:#}");
        }
    }
}

/// Fails unless `data` is a server's data directory. The other commands make one that isn't there
/// yet; these would then report on, or set the owner of, a server nobody runs.
pub fn check_data(data: &Path) -> anyhow::Result<()> {
    let path = data.join("fireside.db");
    anyhow::ensure!(
        path.is_file(),
        "there's no server in {}: {} doesn't exist. Give the server's own data directory with --data, and start \
         a new server once before choosing its owner",
        data.display(),
        path.display()
    );
    Ok(())
}

/// `fireside-server owner …`.
pub async fn command(action: OwnerAction, db: &Db) -> anyhow::Result<()> {
    let was = describe(db, db.owner().await?).await?;
    match action {
        OwnerAction::Show => println!("Owner: {was}"),
        OwnerAction::Set { uid, in_advance } => {
            let Some(uid) = Uid::parse(uid.trim()).map(|uid| uid.to_string()) else {
                anyhow::bail!(
                    "'{uid}' isn't a UID. Owners are set by UID (27 characters), because anyone can use any \
                     nickname: use \"Copy identity UID\" in their right-click menu in the app"
                );
            };
            let member = db.member(&uid).await?;
            anyhow::ensure!(
                member.is_some() || in_advance,
                "nobody with the UID {uid} has connected to this server, so the owner is still {was}. Check the \
                 UID, or add --in-advance to appoint someone who hasn't joined yet"
            );
            db.set_owner(Some(&uid)).await?;
            println!("Owner: {} (was {was})", describe(db, Some(uid)).await?);
            match member {
                None => println!("They haven't connected to this server yet. Check the UID is right."),
                Some(m) if m.banned => println!("They're banned, so they can't connect until that's lifted."),
                Some(_) => {}
            }
        }
        OwnerAction::Clear => {
            db.set_owner(None).await?;
            println!("Owner: nobody (was {was})");
        }
    }
    Ok(())
}

/// `nickname (uid)`, or how to say there's nobody.
async fn describe(db: &Db, uid: Option<String>) -> anyhow::Result<String> {
    let Some(uid) = uid else { return Ok("nobody".to_owned()) };
    Ok(match db.member(&uid).await? {
        Some(m) => format!("{} ({uid})", m.nickname),
        None => uid,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use fireside_proto::{
        AdminAction, ClientMsg, EVERYONE_NAME, EVERYONE_ROLE, PERMISSIONS, Permissions, Role, RoleId, ServerMsg,
        role_icon,
    };

    use super::*;
    use crate::conn::tests::{Device, Server, server};
    use crate::db::now;

    /// The Administrator role the first migration makes.
    const ADMIN_ROLE: RoleId = 1;

    fn role(ctx: &Ctx, id: RoleId) -> Role {
        ctx.roles().iter().find(|r| r.id == id).cloned().unwrap()
    }

    fn update(role: Role) -> ClientMsg {
        let Role { id, name, color, permissions, hoist, mentionable, icon, color_end, .. } = role;
        let role = id;
        ClientMsg::Admin(AdminAction::UpdateRole {
            role,
            name,
            color,
            permissions,
            hoist,
            mentionable,
            icon,
            color_end,
        })
    }

    fn transfer(uid: &str) -> ClientMsg {
        ClientMsg::Admin(AdminAction::TransferOwnership { uid: uid.into() })
    }

    /// Errors and ownership changes `device` was sent.
    fn heard(device: &mut Device) -> (Vec<String>, Vec<Option<String>>) {
        let (mut errors, mut owners) = (Vec::new(), Vec::new());
        for msg in device.received() {
            match msg {
                ServerMsg::Error { message } => errors.push(message),
                ServerMsg::ServerOwner { uid } => owners.push(uid),
                _ => {}
            }
        }
        (errors, owners)
    }

    async fn owned_by(uid: &str) -> Server {
        let s = server().await;
        s.ctx.db.set_owner(Some(uid)).await.unwrap();
        s
    }

    #[tokio::test]
    async fn the_owner_edits_every_role_whatever_roles_they_hold() {
        // Once with no roles at all, once holding the top role.
        for held in [&[][..], &[ADMIN_ROLE]] {
            let s = owned_by("owner").await;
            let _admin = Device::connect(&s.ctx, "admin", true).await;
            let mut owner = Device::with_roles(&s.ctx, "owner", held).await;

            let mut top = role(&s.ctx, ADMIN_ROLE);
            top.name = "Keepers".into();
            top.color = Some(0x123456);
            top.permissions |= Permissions::BAN_MEMBERS;
            owner.send(update(top.clone())).await;
            assert_eq!(heard(&mut owner).0, [""; 0], "holding {held:?}");
            assert_eq!(role(&s.ctx, ADMIN_ROLE), top);

            // Including permissions they don't have themselves, on a role below too.
            let low = s.ctx.db.create_role("low", None, Permissions::NONE, false, false).await.unwrap();
            s.ctx.reload_roles().await.unwrap();
            owner.send(update(Role { permissions: Permissions::ADMINISTRATOR, ..role(&s.ctx, low) })).await;
            assert_eq!(role(&s.ctx, low).permissions, Permissions::ADMINISTRATOR);

            // @everyone still only takes permissions, and names and colours are still checked.
            let everyone = role(&s.ctx, EVERYONE_ROLE);
            let permissions = Permissions::DEFAULT_EVERYONE | Permissions::PIN_MESSAGES;
            let forged = Role { name: "hi".into(), color: Some(1), hoist: true, mentionable: true, ..everyone.clone() };
            owner.send(update(Role { permissions, ..forged })).await;
            assert_eq!(role(&s.ctx, EVERYONE_ROLE), Role { permissions, name: EVERYONE_NAME.into(), ..everyone });
            assert_eq!(heard(&mut owner).0, [""; 0]);
            owner.send(update(Role { name: " ".into(), ..top.clone() })).await;
            owner.send(update(Role { color: Some(0xFF00_0000), ..top.clone() })).await;
            assert_eq!(heard(&mut owner).0.len(), 2);
            assert_eq!(role(&s.ctx, ADMIN_ROLE), Role { position: 2, ..top });
        }
    }

    /// Each permission by itself, given and taken away by an owner holding no roles, and by someone
    /// who only has Manage roles.
    #[tokio::test]
    async fn the_owner_gives_and_takes_every_permission() {
        let s = owned_by("owner").await;
        let low = s.ctx.db.create_role("low", None, Permissions::NONE, false, false).await.unwrap();
        let managers = s.ctx.db.create_role("m", None, Permissions::MANAGE_ROLES, false, false).await.unwrap();
        s.ctx.db.move_role(managers, 2).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        // @everyone lets people do the basics, so nobody lacks those until it's emptied.
        let mut owner = Device::with_roles(&s.ctx, "owner", &[]).await;
        let mut ash = Device::with_roles(&s.ctx, "ash", &[managers]).await;
        owner.send(update(Role { permissions: Permissions::NONE, ..role(&s.ctx, EVERYONE_ROLE) })).await;
        for info in PERMISSIONS {
            let given = Role { permissions: info.perm, ..role(&s.ctx, low) };
            let none = Role { permissions: Permissions::NONE, ..given.clone() };
            ash.received();
            ash.send(update(given.clone())).await;
            let may = info.perm == Permissions::MANAGE_ROLES;
            assert_eq!(heard(&mut ash).0.len(), usize::from(!may), "{}", info.key);
            assert_eq!(role(&s.ctx, low).permissions.has(info.perm), may, "{}", info.key);
            for change in [given, none] {
                owner.send(update(change.clone())).await;
                assert_eq!(role(&s.ctx, low), change, "{}", info.key);
            }
        }
        assert_eq!(heard(&mut owner).0, [""; 0]);
    }

    /// Before [`role_icon::SINCE`] nothing in the answer to a role change names it, so those apps ask
    /// something harmless right after, and take the answer to that as the change being over.
    #[tokio::test]
    async fn a_question_after_a_role_change_is_answered_after_it() {
        let s = owned_by("owner").await;
        let mut owner = Device::with_roles(&s.ctx, "owner", &[]).await.speaking(role_icon::SINCE - 1);
        let mut ash = Device::connect(&s.ctx, "ash", false).await.speaking(role_icon::SINCE - 1);
        let top = role(&s.ctx, ADMIN_ROLE);
        let changed = Role { name: "Keepers".into(), ..top.clone() };
        // Taken, changing nothing, refused, and for a role that's gone.
        for (change, taken) in [
            (changed.clone(), true),
            (changed, true),
            (Role { name: " ".into(), ..top.clone() }, false),
            (Role { id: 99, ..top.clone() }, false),
        ] {
            owner.received();
            owner.send(update(change)).await;
            owner.send(ClientMsg::FetchUser { uid: "role-save-7".into() }).await;
            let mut got = owner.received();
            assert_eq!(got.pop(), Some(ServerMsg::UserUnknown { uid: "role-save-7".into() }));
            assert_eq!(got.iter().any(|m| matches!(m, ServerMsg::RolesUpdated(_))), taken, "{got:?}");
            assert_eq!(got.iter().any(|m| matches!(m, ServerMsg::Error { .. })), !taken, "{got:?}");
        }
        // Also for someone who may do neither.
        ash.received();
        ash.send(update(top)).await;
        ash.send(ClientMsg::FetchUser { uid: "role-save-8".into() }).await;
        let got = ash.received();
        assert!(matches!(got.as_slice(), [ServerMsg::Error { .. }, ServerMsg::UserUnknown { .. }]), "{got:?}");
    }

    #[tokio::test]
    async fn the_owner_cant_leave_nobody_with_administrator() {
        let s = owned_by("owner").await;
        let _admin = Device::connect(&s.ctx, "admin", true).await;
        let mut owner = Device::connect(&s.ctx, "owner", false).await;
        let top = role(&s.ctx, ADMIN_ROLE);
        owner.send(update(Role { permissions: Permissions::NONE, ..top.clone() })).await;
        assert!(heard(&mut owner).0[0].contains("nobody with the Administrator permission"));
        assert_eq!(role(&s.ctx, ADMIN_ROLE), top);
    }

    #[tokio::test]
    async fn owning_the_server_gives_nothing_but_role_editing() {
        let s = owned_by("owner").await;
        let admin = Device::connect(&s.ctx, "admin", true).await;
        let mut owner = Device::connect(&s.ctx, "owner", false).await;
        let top = role(&s.ctx, ADMIN_ROLE);
        let create = AdminAction::CreateRole {
            name: "mine".into(),
            color: None,
            permissions: Permissions::NONE,
            hoist: false,
            mentionable: false,
        };
        let refused = [
            create,
            AdminAction::DeleteRole { role: ADMIN_ROLE },
            AdminAction::MoveRole { role: ADMIN_ROLE, position: 1 },
            AdminAction::SetMemberRole { uid: "owner".into(), role: ADMIN_ROLE, granted: true },
            AdminAction::Kick { session: admin.session(), reason: String::new() },
            AdminAction::ServerUpdate { install: false },
        ];
        for action in refused {
            owner.send(ClientMsg::Admin(action.clone())).await;
            assert_eq!(heard(&mut owner).0.len(), 1, "{action:?}");
        }
        assert_eq!(*s.ctx.roles(), [role(&s.ctx, EVERYONE_ROLE), top]);
        assert!(s.ctx.db.member_roles("owner").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn nobody_else_can_edit_the_top_role_or_take_ownership() {
        let s = owned_by("owner").await;
        // A role called Owner means nothing.
        let named = s.ctx.db.create_role("Owner", None, Permissions::MANAGE_ROLES, true, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let top = role(&s.ctx, ADMIN_ROLE);
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut fake = Device::with_roles(&s.ctx, "fake", &[named]).await;
        let mut plain = Device::connect(&s.ctx, "plain", false).await;
        s.ctx.db.upsert_user("owner", &[0; 32], "owner", 8).await.unwrap();

        for device in [&mut admin, &mut fake, &mut plain] {
            device.send(update(Role { name: "mine".into(), ..top.clone() })).await;
            for uid in ["admin", "fake", "plain", "owner"] {
                device.send(transfer(uid)).await;
            }
            let (errors, owners) = heard(device);
            assert_eq!((errors.len(), owners.len()), (5, 0), "{errors:?}");
        }
        assert_eq!(role(&s.ctx, ADMIN_ROLE), top);
        assert_eq!(s.ctx.db.owner().await.unwrap().as_deref(), Some("owner"));

        // Someone with Manage roles still can't add what they lack, nor edit their own role.
        let low = s.ctx.db.create_role("low", None, Permissions::NONE, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        fake.send(update(Role { permissions: Permissions::BAN_MEMBERS, ..role(&s.ctx, low) })).await;
        fake.send(update(Role { name: "Me".into(), ..role(&s.ctx, named) })).await;
        assert_eq!(heard(&mut fake).0.len(), 2);
        fake.send(update(Role { name: "Lower".into(), ..role(&s.ctx, low) })).await;
        assert_eq!(role(&s.ctx, low).name, "Lower");
    }

    #[tokio::test]
    async fn a_server_nobody_has_set_an_owner_on_has_none() {
        let mut s = server().await;
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        assert_eq!(s.ctx.db.owner().await.unwrap(), None);
        assert!(!s.ctx.is_owner("admin").await.unwrap() && !s.ctx.is_owner("").await.unwrap());
        admin.send(transfer("admin")).await;
        admin.send(update(Role { name: "mine".into(), ..role(&s.ctx, ADMIN_ROLE) })).await;
        assert_eq!(heard(&mut admin).0.len(), 2);
        s.restart().await;
        assert_eq!(s.ctx.db.owner().await.unwrap(), None, "a restart promotes nobody either");
    }

    #[tokio::test]
    async fn upgrading_an_existing_server_leaves_it_without_an_owner() {
        // As a server from before owners left it: administrators, other roles, and no table.
        let mut s = server().await;
        Device::connect(&s.ctx, "admin", true).await.disconnect();
        let both = Permissions::MANAGE_EMOJI | Permissions::MANAGE_SOUNDBOARD;
        let keepers = s.ctx.db.create_role("Keepers", Some(0x112233), both, true, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        Device::with_roles(&s.ctx, "ash", &[keepers]).await.disconnect();
        let roles = s.ctx.db.roles().await.unwrap();
        let pool = &s.ctx.db.pool;
        sqlx::query("DROP TABLE server_owner").execute(pool).await.unwrap();
        sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 31").execute(pool).await.unwrap();
        s.restart().await;
        assert_eq!(s.ctx.db.owner().await.unwrap(), None);
        assert_eq!(s.ctx.db.roles().await.unwrap(), roles);
        assert_eq!(s.ctx.db.member_roles("admin").await.unwrap(), [ADMIN_ROLE]);
        assert_eq!(s.ctx.db.member_roles("ash").await.unwrap(), [keepers]);
        s.ctx.db.set_owner(Some("admin")).await.unwrap();
        assert!(s.ctx.is_owner("admin").await.unwrap());
    }

    #[tokio::test]
    async fn a_transfer_counts_at_once_on_every_session() {
        let mut s = owned_by("owner").await;
        let mut owner = Device::connect(&s.ctx, "owner", false).await;
        let mut phone = Device::connect(&s.ctx, "owner", false).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let mut top = role(&s.ctx, ADMIN_ROLE);

        // Not to a stranger, someone banned or themselves.
        s.ctx.db.upsert_user("banned", &[0; 32], "banned", 8).await.unwrap();
        s.ctx.db.ban("banned", "spam").await.unwrap();
        for uid in ["stranger", "banned", "owner"] {
            owner.send(transfer(uid)).await;
        }
        let (errors, owners) = heard(&mut owner);
        assert_eq!((errors.len(), owners.len()), (3, 0), "{errors:?}");

        owner.send(transfer("ash")).await;
        for device in [&mut owner, &mut phone, &mut ash] {
            assert_eq!(heard(device), (vec![], vec![Some("ash".to_owned())]));
        }
        for device in [&mut owner, &mut phone] {
            device.send(update(Role { name: "old".into(), ..top.clone() })).await;
            device.send(transfer("owner")).await;
            assert_eq!(heard(device).0.len(), 2);
        }
        assert_eq!(role(&s.ctx, ADMIN_ROLE), top);
        top.name = "new".into();
        ash.send(update(top.clone())).await;
        assert_eq!(role(&s.ctx, ADMIN_ROLE), top);

        s.restart().await;
        assert!(s.ctx.is_owner("ash").await.unwrap() && !s.ctx.is_owner("owner").await.unwrap());
    }

    #[tokio::test]
    async fn the_host_replaces_the_owner_of_a_running_server() {
        let s = owned_by("owner").await;
        s.ctx.announce_owner().await.unwrap();
        let mut owner = Device::connect(&s.ctx, "owner", false).await;
        let next = Uid::from_public_key(&[7; 32]).to_string();

        s.ctx.db.upsert_user(&next, &[7; 32], "next", 8).await.unwrap();
        command(OwnerAction::Set { uid: next.clone(), in_advance: false }, &s.ctx.db).await.unwrap();
        // Refused from the next request, before the server has noticed to tell anyone.
        owner.send(update(Role { name: "old".into(), ..role(&s.ctx, ADMIN_ROLE) })).await;
        owner.send(transfer(&next)).await;
        assert_eq!(heard(&mut owner).0.len(), 2);
        s.ctx.announce_owner().await.unwrap();
        s.ctx.announce_owner().await.unwrap();
        assert_eq!(heard(&mut owner).1, [Some(next.clone())], "told once");

        // Nicknames aren't taken, and leave it as it was.
        assert!(command(OwnerAction::Set { uid: "owner".into(), in_advance: true }, &s.ctx.db).await.is_err());
        assert_eq!(s.ctx.db.owner().await.unwrap(), Some(next));
        command(OwnerAction::Clear, &s.ctx.db).await.unwrap();
        s.ctx.announce_owner().await.unwrap();
        assert_eq!(heard(&mut owner).1, [None]);
    }

    #[tokio::test]
    async fn owning_one_server_means_nothing_on_another() {
        let mine = owned_by("owner").await;
        let other = owned_by("someone").await;
        for (s, edits) in [(&mine, true), (&other, false)] {
            let mut owner = Device::connect(&s.ctx, "owner", false).await;
            owner.send(update(Role { name: "Keepers".into(), ..role(&s.ctx, ADMIN_ROLE) })).await;
            assert_eq!(role(&s.ctx, ADMIN_ROLE).name == "Keepers", edits);
        }
    }

    #[tokio::test]
    async fn ownership_outlasts_being_pruned() {
        let s = owned_by("owner").await;
        Device::connect(&s.ctx, "owner", false).await.disconnect();
        let gone = s.ctx.db.prune_members(&["owner".to_owned()], now() + 1).await.unwrap();
        assert_eq!(gone, ["owner"]);
        assert!(s.ctx.is_owner("owner").await.unwrap());
    }

    #[test]
    fn uids_that_start_with_a_dash_can_be_given() {
        use clap::Parser;
        let uid = "-AAAAAAAAAAAAAAAAAAAAAAAAAA";
        assert!(Uid::parse(uid).is_some());
        let cli = crate::Cli::try_parse_from(["fireside-server", "owner", "set", uid]).unwrap();
        let Some(crate::Command::Owner { action: OwnerAction::Set { uid: read, in_advance: false } }) = cli.command
        else {
            panic!("not read as owner set")
        };
        assert_eq!(read, uid);
        for args in [["set", "--in-advance", uid], ["set", uid, "--in-advance"]] {
            let cli = crate::Cli::try_parse_from(["fireside-server", "owner"].into_iter().chain(args)).unwrap();
            let Some(crate::Command::Owner { action: OwnerAction::Set { uid: read, in_advance: true } }) = cli.command
            else {
                panic!("{args:?} isn't read as owner set --in-advance")
            };
            assert_eq!(read, uid);
        }
    }

    /// Connects over the network and asks to sign in as `identity`. The connection stays up as
    /// long as what's returned.
    pub(crate) async fn knock(
        s: &Server,
        identity: &fireside_identity::Identity,
        privilege_key: Option<String>,
    ) -> (quinn::Connection, quinn::SendStream, quinn::RecvStream) {
        let made = rcgen::generate_simple_self_signed(vec![fireside_proto::TLS_SERVER_NAME.to_owned()]).unwrap();
        let tls = crate::tls::ServerTls {
            cert: made.cert.der().clone(),
            key: rustls::pki_types::PrivateKeyDer::Pkcs8(made.signing_key.serialize_der().into()),
            fingerprint: String::new(),
        };
        let local = "127.0.0.1:0".parse().unwrap();
        let server = quinn::Endpoint::server(crate::tls::quic_server_config(&tls, None).unwrap(), local).unwrap();
        let address = server.local_addr().unwrap();
        let ctx = s.ctx.clone();
        tokio::spawn(async move { crate::conn::handle(server.accept().await.unwrap(), ctx).await });

        let mut roots = rustls::RootCertStore::empty();
        roots.add(tls.cert).unwrap();
        let mut crypto = rustls::ClientConfig::builder_with_provider(crate::tls::provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        crypto.alpn_protocols = vec![fireside_proto::ALPN.to_vec()];
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(crypto).unwrap();
        let config = quinn::ClientConfig::new(Arc::new(crypto));
        let client = quinn::Endpoint::client(local).unwrap();
        let conn = client.connect_with(config, address, fireside_proto::TLS_SERVER_NAME).unwrap().await.unwrap();
        let mut keying = [0; fireside_proto::AUTH_EXPORTER_LEN];
        conn.export_keying_material(&mut keying, fireside_proto::AUTH_EXPORTER_LABEL, b"").unwrap();
        let (mut send, recv) = conn.open_bi().await.unwrap();
        let hello = ClientMsg::Hello {
            version: fireside_proto::PROTOCOL_VERSION,
            public_key: identity.public_key(),
            counter: identity.counter(),
            nickname: "newcomer".into(),
            avatar: None,
            signature: identity.sign_session(&keying).to_vec(),
            privilege_key,
            profile: Default::default(),
            sign_in: None,
        };
        fireside_proto::write_frame(&mut send, &hello).await.unwrap();
        (conn, send, recv)
    }

    /// Signs in as a new identity, and says who it was told owns the server.
    async fn join(s: &Server) -> (quinn::Connection, quinn::SendStream, quinn::RecvStream, Option<String>) {
        let identity = fireside_identity::Identity::generate("newcomer").unwrap();
        let (conn, send, mut recv) = knock(s, &identity, None).await;
        let mut owner = None;
        loop {
            match fireside_proto::read_frame(&mut recv).await.unwrap() {
                ServerMsg::ServerOwner { uid } => owner = uid,
                ServerMsg::Rejected(reason) => panic!("rejected: {reason}"),
                // Sent after the owner, to everyone.
                ServerMsg::VideoLimits(_) => return (conn, send, recv, owner),
                _ => {}
            }
        }
    }

    #[tokio::test]
    async fn someone_joining_between_two_changes_on_the_host_ends_up_with_the_right_owner() {
        let mut s = owned_by("a").await;
        s.restart().await;
        s.ctx.config.write().unwrap().min_security_level = 0;
        let mut here = Device::connect(&s.ctx, "here", false).await;
        s.ctx.db.set_owner(Some("b")).await.unwrap();
        let (_conn, _send, mut recv, told) = join(&s).await;
        assert_eq!(told.as_deref(), Some("b"));

        // Back before the server's next look at the database, which sees what it saw last time.
        s.ctx.db.set_owner(Some("a")).await.unwrap();
        let guard = s.ctx.role_lock.lock().await;
        s.ctx.announce_owner().await.unwrap();
        drop(guard);
        let told = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let ServerMsg::ServerOwner { uid } = fireside_proto::read_frame(&mut recv).await.unwrap() {
                    return uid;
                }
            }
        });
        assert_eq!(told.await.expect("the newcomer still thinks it's b").as_deref(), Some("a"));
        // So does everyone else, having been told of both.
        assert_eq!(heard(&mut here).1, [Some("b".to_owned()), Some("a".to_owned())]);
    }

    #[tokio::test]
    async fn an_unclaimed_server_keeps_a_role_for_its_admin_key() {
        // Someone who can delete roles too, ranked above Admin.
        let s = owned_by("owner").await;
        let boss = s.ctx.db.create_role("Boss", None, Permissions::MANAGE_ROLES, false, false).await.unwrap();
        s.ctx.db.move_role(boss, 99).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut owner = Device::with_roles(&s.ctx, "owner", &[boss]).await;
        let top = role(&s.ctx, ADMIN_ROLE);
        let strip = |role: Role| update(Role { permissions: Permissions::NONE, ..role });
        let delete = |role| ClientMsg::Admin(AdminAction::DeleteRole { role });

        for refused in [strip(top.clone()), delete(ADMIN_ROLE)] {
            owner.send(refused).await;
            let errors = heard(&mut owner).0;
            assert!(errors.len() == 1 && errors[0].contains("admin key"), "{errors:?}");
        }
        assert_eq!(role(&s.ctx, ADMIN_ROLE), top);
        // With a second role for the key, either may go, then not the other.
        owner.send(update(Role { permissions: Permissions::ADMINISTRATOR, ..role(&s.ctx, boss) })).await;
        assert_eq!(heard(&mut owner).0, [""; 0]);
        s.ctx.db.set_member_role("owner", boss, false).await.unwrap();
        owner.send(strip(top.clone())).await;
        assert_eq!(heard(&mut owner).0, [""; 0]);
        assert_eq!(role(&s.ctx, ADMIN_ROLE).permissions, Permissions::NONE);
        owner.send(strip(role(&s.ctx, boss))).await;
        assert_eq!(heard(&mut owner).0.len(), 1);

        // What the key grants is still an administrator's role.
        let key = s.ctx.db.create_privilege_key(crate::db::ADMIN_GROUP).await.unwrap();
        let redeemed = s.ctx.db.redeem_privilege_key(&key, "owner").await.unwrap().unwrap();
        assert!(redeemed.role.unwrap().permissions.contains(Permissions::ADMINISTRATOR));
    }

    #[tokio::test]
    async fn deleting_one_of_two_administrator_roles_nobody_has_is_fine() {
        let s = owned_by("owner").await;
        let boss = s.ctx.db.create_role("Boss", None, Permissions::MANAGE_ROLES, false, false).await.unwrap();
        s.ctx.db.move_role(boss, 99).await.unwrap();
        let spare = s.ctx.db.create_role("Spare", None, Permissions::ADMINISTRATOR, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut owner = Device::with_roles(&s.ctx, "owner", &[boss]).await;
        owner.send(ClientMsg::Admin(AdminAction::DeleteRole { role: ADMIN_ROLE })).await;
        assert_eq!(heard(&mut owner).0, [""; 0]);
        owner.send(ClientMsg::Admin(AdminAction::DeleteRole { role: spare })).await;
        assert_eq!(heard(&mut owner).0.len(), 1);
        assert_eq!(s.ctx.db.role_for_group(crate::db::ADMIN_GROUP).await.unwrap().map(|r| r.id), Some(spare));
    }

    #[tokio::test]
    async fn a_uid_nobody_has_connected_with_needs_a_flag() {
        let s = owned_by("owner").await;
        let uid = Uid::from_public_key(&[9; 32]).to_string();
        let set = |in_advance| command(OwnerAction::Set { uid: uid.clone(), in_advance }, &s.ctx.db);
        let error = set(false).await.unwrap_err().to_string();
        assert!(error.contains("--in-advance") && error.contains(&uid), "{error}");
        assert_eq!(s.ctx.db.owner().await.unwrap().as_deref(), Some("owner"));
        set(true).await.unwrap();
        assert_eq!(s.ctx.db.owner().await.unwrap(), Some(uid.clone()));
    }
}
