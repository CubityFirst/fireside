//! Role icons (see [`fireside_proto::role_icon`]). They're set with the rest of a role, in
//! [`crate::conn`]; here are the ones that go because their emoji did. Uploaded pictures can't go
//! from under a role: the server never deletes any.

use fireside_proto::EmojiId;

use crate::db::Db;

impl Db {
    /// Takes the icon from every role whose emoji isn't one of `emoji`, the server's. Returns
    /// whether any had one.
    pub async fn drop_lost_role_icons(&self, emoji: &[EmojiId]) -> anyhow::Result<bool> {
        let done = sqlx::query(
            "UPDATE roles SET icon_emoji = NULL
             WHERE icon_emoji IS NOT NULL AND icon_emoji NOT IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::to_string(emoji)?)
        .execute(&self.pool)
        .await?;
        Ok(done.rows_affected() > 0)
    }
}

#[cfg(test)]
mod tests {
    use fireside_proto::role_icon::{MAX_ICON_BYTES, SINCE};
    use fireside_proto::{
        AdminAction, ClientMsg, EVERYONE_ROLE, ImageHash, Permissions, Role, RoleIcon, RoleId, ServerMsg, image,
    };

    use crate::Ctx;
    use crate::conn::tests::{Device, Server, server};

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

    /// `role` as it is now, given `icon`.
    fn with_icon(ctx: &Ctx, id: RoleId, icon: Option<RoleIcon>) -> ClientMsg {
        update(Role { icon, ..role(ctx, id) })
    }

    /// A one pixel PNG with `extra` bytes after the picture, so each is a file of its own.
    fn picture(extra: usize) -> (ImageHash, Vec<u8>) {
        let png = "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c489\
                   0000000d49444154789c6360f8cfc0f01f0005000180a5a4c1ef0000000049454e44ae426082";
        let mut bytes = hex::decode(png).unwrap();
        bytes.resize(bytes.len() + extra, 0);
        (image::validate(&bytes).unwrap(), bytes)
    }

    /// Why it was refused, whether the roles changed, and whether it was said to be over: that
    /// always comes last.
    fn answer(device: &mut Device, id: RoleId) -> (Vec<String>, bool, bool) {
        let got = device.received();
        let done = got.iter().position(|m| *m == ServerMsg::RoleUpdateDone { role: id });
        let told = |m: &ServerMsg| matches!(m, ServerMsg::RolesUpdated(_) | ServerMsg::Error { .. });
        assert!(done.is_none_or(|at| !got[at..].iter().any(told)), "{got:?}");
        let changed = got.iter().any(|m| matches!(m, ServerMsg::RolesUpdated(_)));
        let errors = got.into_iter().filter_map(|m| match m {
            ServerMsg::Error { message } => Some(message),
            _ => None,
        });
        (errors.collect(), changed, done.is_some())
    }

    fn taken() -> (Vec<String>, bool, bool) {
        (Vec::new(), true, true)
    }

    /// The icon of `id` in the last role list `device` was sent.
    fn told(device: &mut Device, id: RoleId) -> Option<Option<RoleIcon>> {
        let mut lists = device.received().into_iter().filter_map(|m| match m {
            ServerMsg::RolesUpdated(roles) => Some(roles.iter().find(|r| r.id == id).unwrap().icon),
            _ => None,
        });
        lists.next_back()
    }

    /// A server with a role called Crew, and its administrator.
    async fn with_crew() -> (Server, RoleId, Device) {
        let s = server().await;
        let crew = s.ctx.db.create_role("Crew", Some(0x112233), Permissions::NONE, true, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let admin = Device::connect(&s.ctx, "admin", true).await;
        (s, crew, admin)
    }

    /// Adds an emoji, or gives the one called that a new picture. Returns its id.
    async fn add_emoji(ctx: &Ctx, admin: &mut Device, name: &str, extra: usize) -> u32 {
        let (hash, bytes) = picture(extra);
        ctx.db.put_image(&hash, &bytes).await.unwrap();
        admin.send(ClientMsg::Admin(AdminAction::AddEmoji { name: name.into(), image: hash })).await;
        ctx.config().custom_emoji().iter().find(|e| e.name == name).unwrap().id
    }

    #[tokio::test]
    async fn whoever_may_edit_the_role_sets_its_icon() {
        let (s, crew, mut admin) = with_crew().await;
        let icon = Some(RoleIcon::Emoji(add_emoji(&s.ctx, &mut admin, "star", 0).await));
        let managers = s.ctx.db.create_role("m", None, Permissions::MANAGE_ROLES, false, false).await.unwrap();
        s.ctx.db.move_role(managers, 2).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        s.ctx.db.set_owner(Some("owner")).await.unwrap();
        let mut ash = Device::with_roles(&s.ctx, "ash", &[crew]).await;
        let mut manager = Device::with_roles(&s.ctx, "manager", &[managers]).await;
        let mut owner = Device::with_roles(&s.ctx, "owner", &[]).await;

        // A picture the server would have to ask for first: it doesn't, of someone who may not.
        for icon in [icon, Some(RoleIcon::Image([3; 32]))] {
            ash.received();
            ash.send(with_icon(&s.ctx, crew, icon)).await;
            let why = "you need the Manage roles permission to do that".to_owned();
            assert_eq!(answer(&mut ash, crew), (vec![why], false, true));
            for (manages, id) in [(true, managers), (true, ADMIN_ROLE), (false, ADMIN_ROLE)] {
                let device = if manages { &mut manager } else { &mut admin };
                device.received();
                device.send(with_icon(&s.ctx, id, icon)).await;
                let (errors, changed, done) = answer(device, id);
                assert!(errors.len() == 1 && errors[0].contains("is ranked") && !changed && done, "{errors:?}");
            }
        }
        assert!(s.ctx.roles().iter().all(|r| r.icon.is_none()));

        manager.received();
        manager.send(with_icon(&s.ctx, crew, icon)).await;
        assert_eq!(answer(&mut manager, crew), taken());
        assert_eq!(told(&mut ash, crew), Some(icon), "everyone hears of it");
        owner.received();
        owner.send(with_icon(&s.ctx, ADMIN_ROLE, icon)).await;
        assert_eq!(answer(&mut owner, ADMIN_ROLE), taken());
        assert_eq!((role(&s.ctx, crew).icon, role(&s.ctx, ADMIN_ROLE).icon), (icon, icon));

        // @everyone has none, as it has no colour.
        owner.send(with_icon(&s.ctx, EVERYONE_ROLE, icon)).await;
        assert_eq!(role(&s.ctx, EVERYONE_ROLE).icon, None);
    }

    #[tokio::test]
    async fn icons_the_server_wont_take_change_nothing() {
        let (s, crew, mut admin) = with_crew().await;
        let star = add_emoji(&s.ctx, &mut admin, "star", 0).await;
        let (big, bytes) = picture(MAX_ICON_BYTES);
        s.ctx.db.put_image(&big, &bytes).await.unwrap();
        // Fine as an avatar, and too much here.
        assert!(bytes.len() < fireside_proto::MAX_IMAGE_BYTES);
        // Sounds are kept with the pictures.
        s.ctx.db.put_image(&[8; 32], b"a sound").await.unwrap();
        for (icon, why) in [
            (RoleIcon::Emoji(star + 1), "that emoji isn't on this server"),
            (RoleIcon::Emoji(0), "that emoji isn't on this server"),
            (RoleIcon::Image(big), "role icons can be at most 256 KB"),
            (RoleIcon::Image([8; 32]), ""),
        ] {
            admin.received();
            // Nor does the rest of the change go through.
            admin.send(update(Role { name: "Other".into(), icon: Some(icon), ..role(&s.ctx, crew) })).await;
            let (errors, changed, done) = answer(&mut admin, crew);
            assert!(errors.len() == 1 && errors[0].starts_with(why) && !changed && done, "{icon:?}: {errors:?}");
            assert_eq!((role(&s.ctx, crew).name.as_str(), role(&s.ctx, crew).icon), ("Crew", None));
        }
        // What's uploaded isn't a picture.
        admin.send(with_icon(&s.ctx, crew, Some(RoleIcon::Image([5; 32])))).await;
        assert_eq!(answer(&mut admin, crew), (Vec::new(), false, false), "still waiting");
        admin.send(ClientMsg::UploadImage { bytes: b"not a picture".to_vec() }).await;
        let (errors, changed, done) = answer(&mut admin, crew);
        assert!(errors.len() == 1 && !changed && done, "{errors:?}");
        // Or it never comes, and too much else has been asked for since.
        for i in 10..15 {
            admin.send(ClientMsg::Admin(AdminAction::AddEmoji { name: format!("e{i}"), image: [i; 32] })).await;
            if i == 10 {
                admin.send(with_icon(&s.ctx, crew, Some(RoleIcon::Image([5; 32])))).await;
            }
        }
        let (errors, changed, done) = answer(&mut admin, crew);
        assert!(errors.len() == 1 && !changed && done, "{errors:?}");
        assert_eq!(role(&s.ctx, crew).icon, None);
    }

    #[tokio::test]
    async fn an_uploaded_icon_is_over_once_its_picture_is_here() {
        let (mut s, crew, mut admin) = with_crew().await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let (hash, bytes) = picture(3);
        let icon = Some(RoleIcon::Image(hash));
        admin.received();
        admin.send(with_icon(&s.ctx, crew, icon)).await;
        admin.send(ClientMsg::FetchUser { uid: "nobody".into() }).await;
        // Anything asked after it is answered first.
        let asked = [ServerMsg::NeedImage { hash }, ServerMsg::UserUnknown { uid: "nobody".into() }];
        assert_eq!(admin.received(), asked);
        admin.send(ClientMsg::UploadImage { bytes: bytes.clone() }).await;
        assert_eq!(answer(&mut admin, crew), taken());
        assert_eq!(told(&mut ash, crew), Some(icon));

        s.restart().await;
        assert_eq!(role(&s.ctx, crew).icon, icon);
        assert_eq!(s.ctx.db.image(&hash).await.unwrap(), Some(bytes));
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        admin.send(with_icon(&s.ctx, crew, None)).await;
        s.restart().await;
        assert_eq!(role(&s.ctx, crew).icon, None, "cleared for good");
    }

    #[tokio::test]
    async fn a_late_picture_doesnt_undo_a_newer_change_or_get_past_a_lost_permission() {
        let (s, crew, mut admin) = with_crew().await;
        let (hash, bytes) = picture(4);
        admin.send(with_icon(&s.ctx, crew, Some(RoleIcon::Image(hash)))).await;
        admin.send(update(Role { name: "Newer".into(), ..role(&s.ctx, crew) })).await;
        admin.send(ClientMsg::UploadImage { bytes }).await;
        assert_eq!((role(&s.ctx, crew).name.as_str(), role(&s.ctx, crew).icon), ("Newer", None));

        let managers = s.ctx.db.create_role("m", None, Permissions::MANAGE_ROLES, false, false).await.unwrap();
        s.ctx.db.move_role(managers, 2).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        let mut ash = Device::with_roles(&s.ctx, "ash", &[managers]).await;
        let (hash, bytes) = picture(5);
        ash.send(with_icon(&s.ctx, crew, Some(RoleIcon::Image(hash)))).await;
        admin.send(update(Role { permissions: Permissions::NONE, ..role(&s.ctx, managers) })).await;
        ash.received();
        ash.send(ClientMsg::UploadImage { bytes }).await;
        assert_eq!(answer(&mut ash, crew).0, ["you need the Manage roles permission to do that"]);
        assert_eq!(role(&s.ctx, crew).icon, None);
    }

    #[tokio::test]
    async fn a_picture_for_a_role_deleted_meanwhile_is_ignored() {
        let (s, crew, mut admin) = with_crew().await;
        let (hash, bytes) = picture(6);
        admin.send(with_icon(&s.ctx, crew, Some(RoleIcon::Image(hash)))).await;
        admin.send(ClientMsg::Admin(AdminAction::DeleteRole { role: crew })).await;
        admin.received();
        admin.send(ClientMsg::UploadImage { bytes }).await;
        assert_eq!(admin.received(), [], "no error about a role that's gone");
        assert!(!s.ctx.db.has_image(&hash).await.unwrap());
    }

    #[tokio::test]
    async fn an_emoji_icon_follows_the_emoji() {
        let (mut s, crew, mut admin) = with_crew().await;
        let star = add_emoji(&s.ctx, &mut admin, "star", 0).await;
        let other = add_emoji(&s.ctx, &mut admin, "other", 1).await;
        let icon = Some(RoleIcon::Emoji(star));
        // The same picture, uploaded for another role.
        let uploaded = Some(RoleIcon::Image(picture(0).0));
        let mates = s.ctx.db.create_role("Mates", None, Permissions::NONE, false, false).await.unwrap();
        s.ctx.reload_roles().await.unwrap();
        admin.send(with_icon(&s.ctx, crew, icon)).await;
        admin.send(with_icon(&s.ctx, mates, uploaded)).await;

        let rename = AdminAction::RenameEmoji { from: "star".into(), to: "sun".into() };
        admin.send(ClientMsg::Admin(rename)).await;
        assert_eq!(add_emoji(&s.ctx, &mut admin, "sun", 2).await, star, "a new picture for the same emoji");
        s.restart().await;
        assert_eq!(role(&s.ctx, crew).icon, icon);

        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        let mut ash = Device::connect(&s.ctx, "ash", false).await;
        let delete = |name: &str| ClientMsg::Admin(AdminAction::DeleteEmoji { name: name.into() });
        admin.send(delete("other")).await;
        assert_eq!(told(&mut ash, crew), None, "one that's nobody's icon");
        assert_eq!(role(&s.ctx, crew).icon, icon);
        admin.send(delete("sun")).await;
        assert_eq!(told(&mut ash, crew), Some(None));
        assert_eq!(role(&s.ctx, mates).icon, uploaded, "that's its own picture");
        s.restart().await;
        assert_eq!((role(&s.ctx, crew).icon, role(&s.ctx, mates).icon), (None, uploaded));
        // Its id isn't given out again, so nothing else can become the icon.
        let mut admin = Device::connect(&s.ctx, "admin", true).await;
        assert!(add_emoji(&s.ctx, &mut admin, "sun", 0).await > other);
    }

    #[tokio::test]
    async fn an_emoji_taken_out_of_the_config_file_takes_the_icon_with_it() {
        let (mut s, crew, mut admin) = with_crew().await;
        let star = add_emoji(&s.ctx, &mut admin, "star", 0).await;
        add_emoji(&s.ctx, &mut admin, "other", 1).await;
        admin.send(with_icon(&s.ctx, crew, Some(RoleIcon::Emoji(star)))).await;
        let mut config = s.ctx.config().clone();
        config.emoji.remove("star");
        config.save(&s.ctx.config_path).unwrap();
        s.restart().await;
        assert_eq!(role(&s.ctx, crew).icon, None);
    }

    #[tokio::test]
    async fn an_older_app_leaves_the_icon_alone() {
        let (s, crew, mut admin) = with_crew().await;
        let icon = Some(RoleIcon::Emoji(add_emoji(&s.ctx, &mut admin, "star", 0).await));
        let mut old = Device::connect(&s.ctx, "ash", true).await.speaking(SINCE - 1);
        admin.send(with_icon(&s.ctx, crew, icon)).await;
        old.received();
        // It sends the whole role without it.
        old.send(update(Role { name: "Hands".into(), icon: None, ..role(&s.ctx, crew) })).await;
        let got = old.received();
        assert!(got.iter().any(|m| matches!(m, ServerMsg::RolesUpdated(_))));
        assert!(!got.iter().any(|m| matches!(m, ServerMsg::RoleUpdateDone { .. })), "it wouldn't know that one");
        let now = role(&s.ctx, crew);
        assert_eq!((now.name.as_str(), now.icon), ("Hands", icon));
        // From one that has icons, that takes it away.
        admin.send(with_icon(&s.ctx, crew, None)).await;
        assert_eq!(role(&s.ctx, crew).icon, None);
    }

    /// Whatever else happens to roles leaves their icons where they were.
    #[tokio::test]
    async fn icons_stay_with_their_role() {
        let (s, crew, mut admin) = with_crew().await;
        let icon = Some(RoleIcon::Emoji(add_emoji(&s.ctx, &mut admin, "star", 0).await));
        admin.send(with_icon(&s.ctx, crew, icon)).await;
        let create = AdminAction::CreateRole {
            name: "new role".into(),
            color: None,
            permissions: Permissions::NONE,
            hoist: false,
            mentionable: false,
        };
        admin.send(ClientMsg::Admin(create)).await;
        let new = s.ctx.roles().iter().find(|r| r.name == "new role").unwrap().id;
        admin.send(ClientMsg::Admin(AdminAction::MoveRole { role: new, position: 2 })).await;
        assert_eq!((role(&s.ctx, crew).icon, role(&s.ctx, new).icon), (icon, None));
        admin.send(ClientMsg::Admin(AdminAction::DeleteRole { role: new })).await;
        assert_eq!(role(&s.ctx, crew).icon, icon);
    }
}
