//! Headless scenes of gradient role colours (see `SCENES`). The tests use them too.

use fireside_core::{Event, ServerEvent};
use fireside_proto::reply::Original;
use fireside_proto::{Reply, RoleIcon, ServerMsg, TextMessage};

use crate::state::{ServerTab, State};
use crate::{ADMIN, MEMBER, MODERATOR, demo_members, demo_roles, role_icon_none, role_icons, set_roles};

pub const PINK: u32 = 0xFF5FA2;
pub const CYAN: u32 = 0x35D0E8;
pub const GOLD: u32 = 0xFFC83D;
pub const VIOLET: u32 = 0x9B6BFF;

/// Everyone in [`names`] who isn't in the plain demo by that name, by who they are there.
pub const LONG: &str = "Wintersong of the Northern Reach";
pub const EMOJI: &str = "🔥 Bram🦊ble 🏳️‍🌈";
pub const ARABIC: &str = "شمس الدين محمد";
pub const LONG_ARABIC: &str = "عبد الرحمن بن محمد الشيرازي الكبير";
pub const DEVANAGARI: &str = "क्षत्रिय श्रीनिवास";

/// Roles → Moderator with no colour of its own.
pub fn none(s: &mut State) {
    role_icon_none(s);
    let mut roles = s.servers[0].roles.clone();
    roles[2].color = None;
    set_roles(s, roles, &[ADMIN, MEMBER]);
}

/// The same in one colour.
pub fn solid(s: &mut State) {
    role_icon_none(s);
}

/// The same in two, saved. Admin is one too, in the list.
pub fn gradient(s: &mut State) {
    role_icon_none(s);
    let mut roles = s.servers[0].roles.clone();
    (roles[1].color, roles[1].color_end) = (Some(GOLD), Some(PINK));
    (roles[2].color, roles[2].color_end) = (Some(PINK), Some(CYAN));
    set_roles(s, roles, &[ADMIN, MEMBER]);
}

/// Another second colour, not saved yet.
pub fn edited(s: &mut State) {
    gradient(s);
    s.set_role_color_end(Some(GOLD));
}

/// That, refused by the server, so it's unsaved again.
pub fn refused(s: &mut State) {
    edited(s);
    s.save_role();
    for msg in [
        ServerMsg::Error { message: "you need the Manage roles permission to do that".into() },
        ServerMsg::RoleUpdateDone { role: MODERATOR },
    ] {
        s.apply(Event::Server { server: 1, event: ServerEvent::Message(msg) });
    }
}

/// Every role is a gradient, with icons on all but Member, and people with short, long, emoji,
/// Arabic and Devanagari names talk, one of them in a reply. The offline ones are listed too.
pub fn names(s: &mut State) {
    role_icons(s);
    let mut roles = demo_roles();
    (roles[1].color, roles[1].color_end) = (Some(GOLD), Some(PINK));
    (roles[2].color, roles[2].color_end) = (Some(PINK), Some(CYAN));
    (roles[3].color, roles[3].color_end) = (Some(CYAN), Some(VIOLET));
    roles[1].icon = Some(RoleIcon::Emoji(3));
    roles[2].icon = Some(RoleIcon::Emoji(2));
    set_roles(s, roles, &[ADMIN, MEMBER]);

    let server = &mut s.servers[0];
    let called = [("Wren", LONG), ("Bramble", EMOJI), ("kestrel", ARABIC), ("Fennel", DEVANAGARI)];
    for (from, to) in called {
        server.users.iter_mut().find(|u| u.nickname == from).expect("demo user").nickname = to.into();
    }
    // One more, so a long right-to-left name with an icon is there as well.
    let mut dawn = server.users.iter().find(|u| u.nickname == LONG).expect("Wren").clone();
    (dawn.session, dawn.uid, dawn.nickname) = (8, "Dawn-uid-0000000000000000000".into(), LONG_ARABIC.into());
    server.users.push(dawn);

    let mut list = server.messages[&1].clone();
    let last = list.last().expect("demo messages").clone();
    let juniper = Original::of(&list[0].author_uid, &list[0].author_nickname, &list[0].body);
    let said = [
        (6, "Bramble", "foxes and flames keep their own colours"),
        (7, "Fennel", "letters that join stay joined"),
        (8, "Dawn", "@Moderator a long name from the other side"),
    ];
    for (id, who, body) in said {
        let author_uid = format!("{who}-uid-0000000000000000000");
        list.push(TextMessage { id, author_uid, author_nickname: who.into(), body: body.into(), ..last.clone() });
    }
    list[7].role_pings = vec![MODERATOR];
    list[6].reply = Some(Reply { to: 1, original: Some(juniper) });
    server.messages.insert(1, list);
    s.select_text_channel(1);
    s.apply(Event::Server { server: 1, event: ServerEvent::Message(ServerMsg::Members(demo_members())) });
}

/// Eighty people, each with a name of their own, who all talk: more than fits in any window.
pub fn crowd(s: &mut State) {
    names(s);
    let server = &mut s.servers[0];
    let one = server.users.iter().find(|u| u.session == 2).expect("Juniper").clone();
    let last = server.messages[&1].last().expect("a message").clone();
    let words = ["Amber", "Birch", "Cobalt", "Drift", "Echo", "Flint", "Grove", "Harbor", "Indigo", "Jasper"];
    let mut list = Vec::new();
    for i in 0..80u32 {
        let (a, b) = (words[i as usize % 10], words[(i as usize / 10 + 3) % 10]);
        let (nickname, uid) = (format!("{a} {b} {i}"), format!("crowd{i}-uid-0000000000000000"));
        let role = [ADMIN, MODERATOR, MEMBER][i as usize % 3];
        server.users.push(fireside_proto::UserInfo {
            session: 100 + i,
            uid: uid.clone(),
            nickname: nickname.clone(),
            roles: vec![role],
            voice_channel: None,
            ..one.clone()
        });
        let body = format!("message {i}");
        let id = 100 + i64::from(i);
        list.push(TextMessage {
            id,
            author_uid: uid,
            author_nickname: nickname,
            body,
            role_pings: Vec::new(),
            ..last.clone()
        });
    }
    server.messages.insert(1, list);
}

/// The Roles tab for someone Moderator is out of reach of.
pub fn locked(s: &mut State) {
    gradient(s);
    let mut roles = s.servers[0].roles.clone();
    roles[3].permissions = fireside_proto::Permissions::MANAGE_ROLES;
    set_roles(s, roles, &[MEMBER]);
    s.open_server_settings(ServerTab::Roles);
    s.select_role(MODERATOR);
}
