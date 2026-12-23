//! Tests of gradient role colours (see [`fireside_proto::role_color`]). They're set with the rest
//! of a role, in [`crate::conn`].

use fireside_proto::role_color::SINCE;
use fireside_proto::{AdminAction, ClientMsg, EVERYONE_ROLE, NameColor, Permissions, Role, RoleId, ServerMsg};

use crate::Ctx;
use crate::conn::tests::{Device, Server, server};

const ADMIN_ROLE: RoleId = 1;
const RED: u32 = 0xE5534B;
const BLUE: u32 = 0x4FA3E8;
const GRADIENT: Option<NameColor> = Some(NameColor::Gradient(RED, BLUE));

fn role(ctx: &Ctx, id: RoleId) -> Role {
    ctx.roles().iter().find(|r| r.id == id).cloned().unwrap()
}

fn update(role: Role) -> ClientMsg {
    let Role { id, name, color, permissions, hoist, mentionable, icon, color_end, .. } = role;
    let role = id;
    ClientMsg::Admin(AdminAction::UpdateRole { role, name, color, permissions, hoist, mentionable, icon, color_end })
}

/// `role` as it is now, in these colours.
fn with_colors(ctx: &Ctx, id: RoleId, color: Option<u32>, color_end: Option<u32>) -> ClientMsg {
    update(Role { color, color_end, ..role(ctx, id) })
}

/// Why `device` was refused, and the colour of `id` in the last role list it was sent.
fn told(device: &mut Device, id: RoleId) -> (Vec<String>, Option<Option<NameColor>>) {
    let (mut errors, mut color) = (Vec::new(), None);
    for msg in device.received() {
        match msg {
            ServerMsg::Error { message } => errors.push(message),
            ServerMsg::RolesUpdated(roles) => color = Some(roles.iter().find(|r| r.id == id).unwrap().name_color()),
            _ => {}
        }
    }
    (errors, color)
}

/// A server with a role called Crew in one colour, and its administrator.
async fn with_crew() -> (Server, RoleId, Device) {
    let s = server().await;
    let crew = s.ctx.db.create_role("Crew", Some(0x112233), Permissions::NONE, true, false).await.unwrap();
    s.ctx.reload_roles().await.unwrap();
    let admin = Device::connect(&s.ctx, "admin", true).await;
    (s, crew, admin)
}

#[tokio::test]
async fn whoever_may_edit_the_role_sets_its_gradient() {
    let (s, crew, mut admin) = with_crew().await;
    let managers = s.ctx.db.create_role("m", None, Permissions::MANAGE_ROLES, false, false).await.unwrap();
    s.ctx.db.move_role(managers, 2).await.unwrap();
    s.ctx.reload_roles().await.unwrap();
    s.ctx.db.set_owner(Some("owner")).await.unwrap();
    let mut ash = Device::with_roles(&s.ctx, "ash", &[crew]).await;
    let mut manager = Device::with_roles(&s.ctx, "manager", &[managers]).await;
    let mut owner = Device::with_roles(&s.ctx, "owner", &[]).await;

    let before = s.ctx.roles().to_vec();
    ash.received();
    ash.send(with_colors(&s.ctx, crew, Some(RED), Some(BLUE))).await;
    assert_eq!(told(&mut ash, crew), (vec!["you need the Manage roles permission to do that".to_owned()], None));
    for (manages, id) in [(true, managers), (true, ADMIN_ROLE), (false, ADMIN_ROLE)] {
        let device = if manages { &mut manager } else { &mut admin };
        device.received();
        device.send(with_colors(&s.ctx, id, Some(RED), Some(BLUE))).await;
        let (errors, color) = told(device, id);
        assert!(errors.len() == 1 && errors[0].contains("is ranked") && color.is_none(), "{errors:?}");
    }
    assert_eq!(s.ctx.roles().to_vec(), before);

    manager.received();
    manager.send(with_colors(&s.ctx, crew, Some(RED), Some(BLUE))).await;
    assert_eq!(told(&mut manager, crew), (Vec::new(), Some(GRADIENT)));
    assert_eq!(told(&mut ash, crew).1, Some(GRADIENT), "everyone hears of it");
    owner.received();
    owner.send(with_colors(&s.ctx, ADMIN_ROLE, Some(BLUE), Some(RED))).await;
    assert_eq!(told(&mut owner, ADMIN_ROLE), (Vec::new(), Some(Some(NameColor::Gradient(BLUE, RED)))));

    // @everyone has none, as it has no colour.
    owner.send(with_colors(&s.ctx, EVERYONE_ROLE, Some(RED), Some(BLUE))).await;
    assert_eq!((role(&s.ctx, EVERYONE_ROLE).color, role(&s.ctx, EVERYONE_ROLE).color_end), (None, None));
}

#[tokio::test]
async fn only_two_valid_colours_go_together() {
    let (s, crew, mut admin) = with_crew().await;
    let before = role(&s.ctx, crew);
    for (color, end, why) in [
        (None, Some(BLUE), "a gradient needs two colours"),
        (Some(RED), Some(0x100_0000), "that isn't a valid colour"),
        (Some(0x100_0000), Some(BLUE), "that isn't a valid colour"),
        (Some(u32::MAX), None, "that isn't a valid colour"),
    ] {
        admin.received();
        // Nor does the rest of the change go through.
        let asked = Role { name: "Other".into(), color, color_end: end, ..before.clone() };
        admin.send(update(asked)).await;
        assert_eq!(told(&mut admin, crew), (vec![why.to_owned()], None));
        assert_eq!(role(&s.ctx, crew), before);
    }
}

#[tokio::test]
async fn a_gradient_outlives_a_restart_and_what_happens_to_other_roles() {
    let (mut s, crew, mut admin) = with_crew().await;
    admin.send(with_colors(&s.ctx, crew, Some(RED), Some(BLUE))).await;
    s.restart().await;
    assert_eq!(role(&s.ctx, crew).name_color(), GRADIENT);

    let mut admin = Device::connect(&s.ctx, "admin", true).await;
    let mut ash = Device::connect(&s.ctx, "ash", false).await;
    let name = "new role".to_owned();
    let (permissions, color) = (Permissions::NONE, None);
    let create = AdminAction::CreateRole { name, color, permissions, hoist: false, mentionable: false };
    admin.send(ClientMsg::Admin(create)).await;
    let new = s.ctx.roles().iter().find(|r| r.name == "new role").unwrap().id;
    assert_eq!(role(&s.ctx, new).name_color(), None);
    admin.send(ClientMsg::Admin(AdminAction::MoveRole { role: new, position: 2 })).await;
    admin.send(ClientMsg::Admin(AdminAction::SetMemberRole { uid: "ash".into(), role: crew, granted: true })).await;
    admin.send(ClientMsg::Admin(AdminAction::DeleteRole { role: new })).await;
    assert_eq!(told(&mut ash, crew).1, Some(GRADIENT));

    // Another second colour, then solid, then none.
    for look in [Some(NameColor::Gradient(RED, 0)), Some(NameColor::Solid(RED)), GRADIENT, None] {
        let (color, end) = (look.map(NameColor::first), look.and_then(NameColor::end));
        admin.send(with_colors(&s.ctx, crew, color, end)).await;
        assert_eq!(told(&mut ash, crew).1, Some(look));
        s.restart().await;
        assert_eq!(role(&s.ctx, crew).name_color(), look, "after a restart");
        admin = Device::connect(&s.ctx, "admin", true).await;
        ash = Device::connect(&s.ctx, "ash", false).await;
    }
}

/// An older app is told the first colour, and sends the whole role back without the second.
#[tokio::test]
async fn an_older_app_only_takes_a_gradient_away_by_changing_the_colour() {
    let (s, crew, mut admin) = with_crew().await;
    // One from right before gradients, and one from before icons too.
    for version in [SINCE - 1, fireside_proto::role_icon::SINCE - 1] {
        let mut old = Device::connect(&s.ctx, "ash", true).await.speaking(version);
        let sent = |role: Role| update(Role { color_end: None, ..role });
        admin.send(with_colors(&s.ctx, crew, Some(RED), Some(BLUE))).await;
        assert_eq!(told(&mut old, crew).1.flatten().map(NameColor::first), Some(RED));

        old.send(sent(role(&s.ctx, crew))).await;
        assert_eq!(role(&s.ctx, crew).name_color(), GRADIENT, "saved as it was");
        old.send(sent(Role { name: "Hands".into(), hoist: false, ..role(&s.ctx, crew) })).await;
        let now = role(&s.ctx, crew);
        assert_eq!((now.name.as_str(), now.hoist, now.name_color()), ("Hands", false, GRADIENT));

        old.send(sent(Role { color: Some(BLUE), ..now.clone() })).await;
        assert_eq!(role(&s.ctx, crew).name_color(), Some(NameColor::Solid(BLUE)), "theirs now");
        admin.send(with_colors(&s.ctx, crew, Some(RED), Some(BLUE))).await;
        old.send(sent(Role { color: None, ..now })).await;
        assert_eq!(role(&s.ctx, crew).name_color(), None, "cleared");
    }
    // From an app that has gradients, leaving out the second colour makes it solid.
    admin.send(with_colors(&s.ctx, crew, Some(RED), Some(BLUE))).await;
    admin.send(with_colors(&s.ctx, crew, Some(RED), None)).await;
    assert_eq!(role(&s.ctx, crew).name_color(), Some(NameColor::Solid(RED)));
}
