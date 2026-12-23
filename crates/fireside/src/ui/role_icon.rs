//! Role icons (see `fireside_proto::role_icon`): the one after a member's name in chat and the
//! member list, and choosing a role's in server settings → Roles, from the server's own emoji or
//! a picture of its own.

use fireside_proto::emoji::CustomEmoji;
use fireside_proto::{ImageHash, Role, RoleIcon, RoleId, role_icon};
use rune::{Align, Color, El, ScrollSpec, Side, SurfaceFit, Tx, col, el, icon, row, text};

use super::custom_emoji;
use super::widgets::{Kind, button, field};
use crate::icons;
use crate::state::{Page, RoleEditor, Server, ServerTab, State};
use crate::theme::{self, Palette};

/// How large the icon is beside a name in chat, and in the member list.
pub const CHAT_SIZE: f32 = 18.0;
pub const MEMBER_SIZE: f32 = 16.0;
/// Longest side an uploaded icon is scaled down to when its file is too large, as for emoji.
const SIDE: u32 = 128;
/// The button the emoji to choose from open beside.
const CHOOSE: &str = "roles/icon-emoji";
/// Emoji in each row of them.
const COLUMNS: usize = 8;

impl Server {
    fn emoji(&self) -> &[CustomEmoji] {
        self.info.as_ref().map_or(&[], |i| i.emoji.as_slice())
    }

    /// The picture `icon` shows, or `None` for an emoji that was deleted.
    pub fn icon_image(&self, icon: RoleIcon) -> Option<ImageHash> {
        icon.image(self.emoji())
    }

    /// The role whose icon someone holding `roles` shows, and its picture.
    fn shown_icon(&self, roles: &[RoleId]) -> Option<(&Role, ImageHash)> {
        role_icon::display_icon(&self.roles, roles, self.emoji())
    }
}

impl State {
    /// Gives the role being edited `icon`, or none. Saved with its other changes.
    pub fn set_role_icon(&mut self, icon: Option<RoleIcon>) {
        if let Some(r) = self.role_form() {
            r.icon = icon;
            r.picking_icon = false;
        }
    }

    /// Shows the server's emoji to choose the icon from, or closes them.
    pub fn toggle_role_icon_picker(&mut self) {
        if let Some(r) = self.role_form() {
            r.picking_icon = !r.picking_icon;
        }
    }

    /// Asks for a picture to be the icon of the role being edited.
    pub fn pick_role_icon(&mut self, tx: &mut Tx) {
        let editing = |s: &State| {
            let role = s.server_form.as_ref()?.role.as_ref()?.id;
            Some((s.current()?.bookmark.id, role))
        };
        let Some(asked) = editing(self) else { return };
        self.pick_server_image(tx, "Choose a role icon", (role_icon::MAX_ICON_BYTES, SIDE), move |s, hash| {
            // Another role may be open by now, or another server's.
            if editing(s) == Some(asked) {
                s.set_role_icon(Some(RoleIcon::Image(hash)));
            }
        });
    }
}

/// The icon that goes after the name of someone holding `roles`, `size` points across, or `None`
/// if they have none (or it hasn't loaded).
pub fn of(s: &State, server: &Server, roles: &[RoleId], size: f32, key: String) -> Option<El> {
    let (role, image) = server.shown_icon(roles)?;
    let image = s.image(Some(image))?;
    let icon = el().key(key).role("img").label(format!("{} role", role.name)).help(role.name.clone());
    Some(icon.size(size, size).pixels_fit(image.pixels(), SurfaceFit::Fit))
}

/// `name` with `icon` right after it. A name too long for the room is cut short, never the icon.
pub fn after(name: El, icon: Option<El>) -> El {
    match icon {
        Some(icon) => row().shrink().gap(5.0).center_y().child(name.shrink()).child(icon),
        None => name,
    }
}

/// The icon as edited, after the role's name on its page.
pub fn preview(s: &State, server: &Server, form: &RoleEditor) -> Option<El> {
    let image = s.image(server.icon_image(form.icon?))?;
    Some(el().key("roles/icon-shown").size(20.0, 20.0).pixels_fit(image.pixels(), SurfaceFit::Fit))
}

/// The role's icon with the ways to change it.
pub fn editor(s: &State, server: &Server, form: &RoleEditor, editable: bool, p: &Palette) -> El {
    let what = match form.icon {
        None => "No icon".to_owned(),
        Some(RoleIcon::Image(_)) => "Uploaded image".to_owned(),
        Some(RoleIcon::Emoji(id)) => match custom_emoji::by_id(server.emoji(), id) {
            Some(e) => format!(":{}:", e.name),
            None => "Deleted emoji".to_owned(),
        },
    };
    let shown = form.icon.and_then(|i| s.image(server.icon_image(i)));
    let shown = match shown {
        Some(image) => el().size(28.0, 28.0).pixels_fit(image.pixels(), SurfaceFit::Fit),
        None => icon(&icons::IMAGE, 20.0).color(p.faint),
    };
    let preview = el().size(40.0, 40.0).center().radius(8.0).fill(p.chrome).child(shown);
    let color = if form.icon.is_some() { p.text } else { p.faint };
    let mut current = row().w_full().h(40.0).gap(12.0).center_y().child(preview).child(
        text(what)
            .key("roles/icon-what")
            .font(theme::BODY)
            .color(color)
            .single_line()
            .truncate_fade()
            .grow(1.0)
            .shrink(),
    );
    if editable && form.icon.is_some() {
        let remove = button("roles/icon-remove", "Remove", Kind::Ghost, p);
        current = current.child(remove.on_press(|s: &mut State| s.set_role_icon(None)));
    }

    let mut emoji = button(CHOOSE, "Choose emoji", Kind::Secondary, p);
    emoji = if server.emoji().is_empty() {
        emoji.disabled(true).dim(0.5).help("This server has no emoji of its own")
    } else if editable {
        emoji.on_press(|s: &mut State| s.toggle_role_icon_picker())
    } else {
        emoji.disabled(true)
    };
    let upload = button("roles/icon-upload", "Upload image", Kind::Secondary, p);
    let upload = if editable {
        upload.on_press(|s: &mut State, tx: &mut Tx| s.pick_role_icon(tx))
    } else {
        upload.disabled(true)
    };
    let ways = row().w_full().flex_wrap().gap(8.0).child(emoji).child(upload);
    let hint = "Shows after members' names in chat and the member list. Someone with several roles gets the icon of \
                the highest one that has one.";
    field("Icon", Some(hint), col().w_full().gap(10.0).child(current).child(ways), p)
}

/// The server's emoji to choose the open role's icon from, and a transparent layer behind them
/// that closes them on an outside press.
pub fn picker(s: &State, p: &Palette) -> Vec<El> {
    let Page::ServerSettings(tab) = s.page else { return Vec::new() };
    let Some(server) = s.current().filter(|sv| sv.shown_tab(tab) == ServerTab::Roles) else { return Vec::new() };
    let Some(form) = s.server_form.as_ref().and_then(|f| f.role.as_ref()).filter(|r| r.picking_icon) else {
        return Vec::new();
    };
    let editable = server.supports(role_icon::SINCE) && server.role(form.id).is_some_and(|r| server.may_edit_role(r));
    if !editable || server.emoji().is_empty() {
        return Vec::new();
    }
    let mut grid = col().w_full().padding(8.0).gap(2.0);
    for line in server.emoji().chunks(COLUMNS) {
        grid = grid.child(row().gap(2.0).children(line.iter().map(|e| {
            let icon = RoleIcon::Emoji(e.id);
            let name = format!(":{}:", e.name);
            el().key(format!("roles/icon-emoji-{}", e.id))
                .role("button")
                .label(name.clone())
                .help(name)
                .size(38.0, 38.0)
                .center()
                .radius(6.0)
                .clip_rounded(6.0)
                .fill(if form.icon == Some(icon) { p.selected } else { Color::TRANSPARENT })
                .hover_fill(p.hover)
                .child(custom_emoji::picture(s, e, 26.0, p))
                .on_press(move |s: &mut State| s.set_role_icon(Some(icon)))
        })));
    }
    let columns = server.emoji().len().min(COLUMNS) as f32;
    let panel = col()
        .key("roles/icon-picker")
        .role("dialog")
        .label("Choose an emoji as the role's icon")
        .w(16.0 + 40.0 * columns)
        .max_h(260.0)
        .radius(12.0)
        .fill(p.sidebar)
        .border(1.0, p.separator)
        .shadow(4.0, 16.0, Color::BLACK.alpha(0.35))
        .clip_rounded(12.0)
        .on_escape(|s: &mut State, _: &mut Tx| s.toggle_role_icon_picker())
        .child(col().key("roles/icon-grid").w_full().max_h(258.0).scroll(ScrollSpec::default()).child(grid))
        .anchored(CHOOSE, Side::Bottom, Align::Start, 8.0);
    let scrim = el()
        .key("roles/icon-scrim")
        .size(8000.0, 8000.0)
        .anchored_backdrop(CHOOSE)
        .on_press(|s: &mut State| s.toggle_role_icon_picker());
    vec![scrim, panel]
}

#[cfg(test)]
mod tests {
    use fireside_core::{Command, Event, ServerEvent};
    use fireside_proto::integration::AuthorKind;
    use fireside_proto::{AdminAction, ClientMsg, EVERYONE_ROLE, Permissions, ServerInfo, ServerMsg};
    use rune::{Env, FileHandle, Key, KeyEvent, Mods, Runtime};

    use super::*;
    use crate::{ADMIN, MEMBER, MODERATOR};

    fn window(scene: fn(&mut State), size: (f32, f32)) -> (Runtime<State>, impl FnMut() -> Vec<Command>) {
        let mut s = crate::offline_state();
        scene(&mut s);
        let (core, mut commands) = fireside_core::CoreHandle::detached();
        s.core = Some(core);
        let mut rt = Runtime::new(s, crate::ui::view, size, Env::new(true, 1.0));
        settle(&mut rt);
        (rt, move || std::iter::from_fn(|| commands.try_recv().ok()).collect())
    }

    fn settle(rt: &mut Runtime<State>) {
        for _ in 0..3 {
            rt.frame(1.0);
        }
    }

    /// The server on screen says `msg`.
    fn says(rt: &mut Runtime<State>, msg: ServerMsg) {
        rt.update(|s, _| s.apply(Event::Server { server: 1, event: ServerEvent::Message(msg) }));
        settle(rt);
    }

    fn roles_change(rt: &mut Runtime<State>, change: impl FnOnce(&mut Vec<Role>)) {
        let mut roles = rt.state.servers[0].roles.clone();
        change(&mut roles);
        says(rt, ServerMsg::RolesUpdated(roles));
    }

    fn info_changes(rt: &mut Runtime<State>, change: impl FnOnce(&mut ServerInfo)) {
        let mut info = rt.state.servers[0].info.clone().unwrap();
        change(&mut info);
        says(rt, ServerMsg::ServerUpdated(info));
    }

    /// `[left, top, right, bottom]` of what has `key`.
    fn place(rt: &Runtime<State>, key: &str) -> Option<[f32; 4]> {
        let e = rt.elements().into_iter().find(|e| e.key.as_deref() == Some(key))?;
        let [x, y, w, h] = e.rect;
        Some([x, y, x + w, y + h])
    }

    /// The left edge and right end of the words nearest after `x` on the line at `y`.
    fn words_after(rt: &Runtime<State>, x: f32, y: f32) -> [f32; 2] {
        let on_line = rt.elements().into_iter().filter(|e| e.text.as_ref().is_some_and(|t| !t.is_empty()));
        on_line
            .map(|e| e.rect)
            .filter(|r| r[0] >= x && r[1] <= y && r[1] + r[3] >= y)
            .map(|r| [r[0], r[0] + r[2]])
            .min_by(|a, b| a[0].total_cmp(&b[0]))
            .expect("words there")
    }

    /// Which role's icon is after `key`'s name.
    fn role_shown(rt: &Runtime<State>, key: &str) -> Option<String> {
        let at = place(rt, &format!("{key}/role-icon"))?;
        let here = |r: [f32; 4]| (r[0] - at[0]).abs() < 0.5 && (r[1] - at[1]).abs() < 0.5;
        let name = ["Admin", "Moderator", "Member"]
            .into_iter()
            .find(|name| rt.find_all_by_role("img", &format!("{name} role")).iter().any(|e| here(e.rect)));
        Some(name.expect("says which role it's for").to_owned())
    }

    #[test]
    fn the_icon_is_between_the_name_and_the_time_and_leaves_no_gap_without_one() {
        let (mut rt, _) = window(crate::role_icon_names, (1240.0, 1200.0));
        let line = |rt: &Runtime<State>| {
            let name = place(rt, "msg-1/author").unwrap();
            (name, words_after(rt, name[2], (name[1] + name[3]) / 2.0))
        };
        let icon = place(&rt, "msg-1/role-icon").unwrap();
        let (name, time) = line(&rt);
        assert!(icon[0] >= name[2] && icon[0] - name[2] < 8.0 && icon[2] <= time[0], "{name:?} {icon:?} {time:?}");
        assert_eq!((icon[2] - icon[0], icon[3] - icon[1]), (CHAT_SIZE, CHAT_SIZE));
        assert_eq!(role_shown(&rt, "msg-1").as_deref(), Some("Moderator"), "the role it's for");
        // Someone with no role, and then nobody with an icon.
        assert!(place(&rt, "msg-3/role-icon").is_none());
        let gap = |rt: &Runtime<State>, key: &str| {
            let name = place(rt, key).unwrap();
            words_after(rt, name[2], (name[1] + name[3]) / 2.0)[0] - name[2]
        };
        let plain = gap(&rt, "msg-3/author");
        assert!((plain - 8.0).abs() < 0.5, "{plain}");
        roles_change(&mut rt, |roles| roles.iter_mut().for_each(|r| r.icon = None));
        assert!(place(&rt, "msg-1/role-icon").is_none() && place(&rt, "member-2/role-icon").is_none());
        assert!((gap(&rt, "msg-1/author") - 8.0).abs() < 0.5);
        assert_eq!(line(&rt).0, name, "the name stays where it was");
    }

    /// One icon for a run of messages, and in the member list too, on and offline.
    #[test]
    fn it_shows_once_a_run_and_in_the_member_list() {
        let (rt, _) = window(crate::role_icon_names, (1240.0, 2400.0));
        let shown = ["msg-5", "msg-6", "msg-8"].map(|key| role_shown(&rt, key));
        assert_eq!(shown.each_ref().map(|s| s.as_deref()), [Some("Moderator"), None, Some("Member")]);
        // ember, Juniper, kestrel, Moss (no roles), and the same for people who left.
        let shown = ["member-1", "member-2", "member-3", "member-4"].map(|key| role_shown(&rt, key));
        assert_eq!(shown.each_ref().map(|s| s.as_deref()), [Some("Admin"), Some("Moderator"), Some("Member"), None]);
        let offline = |nick: &str| role_shown(&rt, &format!("member-offline-{nick}-uid-0000000000000000000"));
        assert_eq!(["Hazel", "Heron", "Sorrel"].map(offline), [Some("Admin".into()), Some("Moderator".into()), None]);
    }

    /// Not the person's UID, which the rest of the row says.
    #[test]
    fn hovering_it_names_the_role() {
        let (mut rt, _) = window(crate::role_icon_names, (1240.0, 1200.0));
        for key in ["msg-1/role-icon", "member-2/role-icon"] {
            let (x, y) = rt.find(key).unwrap();
            rt.pointer_move(x, y);
            rt.frame(0.02);
            let painted = format!("{:?}", rt.frame_snapshot(2.0).snapshot);
            assert!(painted.contains("\"Moderator\"") && !painted.contains("UID "), "{key}");
            rt.pointer_move(600.0, 1100.0);
            settle(&mut rt);
            assert!(!format!("{:?}", rt.frame_snapshot(2.0).snapshot).contains("\"Moderator\""), "{key}: gone again");
        }
    }

    /// Like the colour of the name: chat only knows the roles of who's here.
    #[test]
    fn chat_shows_neither_colour_nor_icon_for_someone_who_left() {
        let (mut rt, _) = window(crate::role_icon_names, (1240.0, 1200.0));
        assert!(role_shown(&rt, "msg-1").is_some());
        says(&mut rt, ServerMsg::UserLeft { session: 2 });
        assert!(rt.find("msg-1/author").is_some() && role_shown(&rt, "msg-1").is_none());
    }

    #[test]
    fn webhooks_and_apps_have_none() {
        let (mut rt, _) = window(crate::role_icon_names, (1240.0, 1200.0));
        // Whatever @everyone has: it can't have an icon.
        roles_change(&mut rt, |roles| {
            roles.iter_mut().find(|r| r.id == EVERYONE_ROLE).unwrap().icon = Some(RoleIcon::Emoji(1));
        });
        assert!(place(&rt, "msg-3/role-icon").is_none(), "nor does it count for people");
        for uid in [AuthorKind::Webhook.uid(3), AuthorKind::App.uid(3)] {
            let mut message = rt.state.servers[0].messages[&1].last().unwrap().clone();
            (message.id, message.author_uid) = (message.id + 1, uid);
            let key = format!("msg-{}/role-icon", message.id);
            says(&mut rt, ServerMsg::Text(message));
            assert!(rt.find(&key).is_none());
        }
        assert!(role_shown(&rt, "msg-1").is_some());
    }

    /// The highest role with an icon, whichever gives the name its colour.
    #[test]
    fn the_highest_role_with_an_icon_wins_live() {
        let (mut rt, _) = window(crate::role_icon_names, (1240.0, 2400.0));
        // Juniper is a Moderator and a Member.
        let shown = |rt: &Runtime<State>| {
            let (chat, list) = (role_shown(rt, "msg-1"), role_shown(rt, "member-2"));
            assert_eq!(chat, list);
            chat
        };
        let color = |rt: &Runtime<State>| {
            let s = &rt.state.servers[0];
            s.name_color(&s.users.iter().find(|u| u.session == 2).unwrap().roles)
        };
        let icon_of = |id: RoleId, icon: Option<RoleIcon>| {
            move |roles: &mut Vec<Role>| roles.iter_mut().find(|r| r.id == id).unwrap().icon = icon
        };
        assert_eq!(shown(&rt).as_deref(), Some("Moderator"));
        let blue = color(&rt);
        roles_change(&mut rt, icon_of(MODERATOR, None));
        assert_eq!((shown(&rt).as_deref(), color(&rt)), (Some("Member"), blue), "cleared");
        roles_change(&mut rt, icon_of(MODERATOR, Some(RoleIcon::Emoji(1))));
        assert_eq!(shown(&rt).as_deref(), Some("Moderator"), "set");
        // An icon needs no colour.
        roles_change(&mut rt, |roles| roles.iter_mut().find(|r| r.id == MODERATOR).unwrap().color = None);
        assert_eq!(shown(&rt).as_deref(), Some("Moderator"));
        assert_ne!(color(&rt), blue);
        // Moved below.
        roles_change(&mut rt, |roles| {
            for r in roles.iter_mut() {
                r.position = match r.id {
                    MODERATOR => 1,
                    MEMBER => 2,
                    _ => r.position,
                };
            }
        });
        assert_eq!(shown(&rt).as_deref(), Some("Member"));
        // Its emoji is renamed, then deleted.
        info_changes(&mut rt, |i| i.emoji.iter_mut().find(|e| e.id == 2).unwrap().name = "bonfire".into());
        assert_eq!(shown(&rt).as_deref(), Some("Member"));
        info_changes(&mut rt, |i| i.emoji.retain(|e| e.id != 2));
        assert_eq!(shown(&rt).as_deref(), Some("Moderator"));
        // Roles taken and given.
        let mut user = rt.state.servers[0].users.iter().find(|u| u.session == 2).unwrap().clone();
        user.roles = vec![MEMBER];
        says(&mut rt, ServerMsg::UserUpdated(user.clone()));
        assert_eq!(shown(&rt), None);
        user.roles = vec![ADMIN, MEMBER];
        says(&mut rt, ServerMsg::UserUpdated(user));
        assert_eq!(shown(&rt).as_deref(), Some("Admin"));
        // The role goes.
        roles_change(&mut rt, |roles| roles.retain(|r| r.id != ADMIN));
        assert_eq!(shown(&rt), None);
    }

    /// Whether `words` are cut short where they run out of room, rather than running on, everywhere
    /// but in the sidebar.
    fn cut_short(rt: &Runtime<State>, words: &str) -> bool {
        let sidebar = place(rt, "chat/composer-box").unwrap()[0];
        let shown = rt.elements().into_iter().filter(|e| e.text.as_deref() == Some(words) && e.rect[0] >= sidebar);
        let cut: Vec<_> = shown.map(|e| e.truncate).collect();
        !cut.is_empty() && cut.iter().all(|&cut| cut)
    }

    /// Names as long as they go are cut short; the icon and what follows it stay in view.
    #[test]
    fn long_names_leave_the_icon_and_the_time_in_view() {
        for width in [940.0, 1240.0, 1920.0] {
            let (rt, _) = window(crate::role_icon_names, (width, 2400.0));
            for key in ["msg-5", "msg-8"] {
                let (name, icon) =
                    (place(&rt, &format!("{key}/author")).unwrap(), place(&rt, &format!("{key}/role-icon")).unwrap());
                let time = words_after(&rt, icon[2], (icon[1] + icon[3]) / 2.0);
                let list = place(&rt, "member-1").unwrap();
                assert!(
                    name[2] <= icon[0] && icon[2] < time[0] && time[1] < list[0],
                    "{width}: {name:?} {icon:?} {time:?}"
                );
                assert_eq!(icon[2] - icon[0], CHAT_SIZE, "{width}: not squeezed");
            }
            // In chat and the member list, and someone offline.
            for name in ["Wintersong of the Northern Reach", "Elderberry Wintersong of the Northern Reaches"] {
                assert!(cut_short(&rt, name), "{width}: {name}");
            }
            // Wren and Bramble, who's muted by the server.
            for key in ["member-5", "member-6"] {
                let (line, icon) = (place(&rt, key).unwrap(), place(&rt, &format!("{key}/role-icon")).unwrap());
                assert!(icon[0] > line[0] + 50.0 && icon[2] <= line[2] - 8.0, "{width}: {icon:?} in {line:?}");
                assert_eq!(icon[2] - icon[0], MEMBER_SIZE, "{width}: not squeezed");
            }
            let badge = rt.elements().into_iter().find(|e| e.key.as_deref() == Some("member-6")).unwrap().rect;
            let icon = place(&rt, "member-6/role-icon").unwrap();
            assert!(icon[2] < badge[0] + badge[2] - 20.0, "{width}: room for the badge");
        }
    }

    // -----------------------------------------------------------------------------------------
    // Choosing one

    fn draft(rt: &Runtime<State>) -> &RoleEditor {
        rt.state.server_form.as_ref().and_then(|f| f.role.as_ref()).unwrap()
    }

    fn click(rt: &mut Runtime<State>, key: &str) {
        assert!(rt.find(key).is_some(), "{key} is shown");
        rt.click(key);
        settle(rt);
    }

    /// The icon in each role update sent.
    fn icons_sent(commands: Vec<Command>) -> Vec<Option<RoleIcon>> {
        commands
            .into_iter()
            .filter_map(|c| match c {
                Command::Send { msg: ClientMsg::Admin(AdminAction::UpdateRole { icon, .. }), .. } => Some(icon),
                _ => None,
            })
            .collect()
    }

    const PAGE: (f32, f32) = (1240.0, 1600.0);

    #[test]
    fn an_emoji_is_an_unsaved_change_until_its_saved() {
        let (mut rt, mut sent) = window(crate::role_icon_none, PAGE);
        assert!(rt.find("roles/icon-remove").is_none() && rt.find("roles/icon-shown").is_none());
        for _ in 0..2 {
            click(&mut rt, "roles/icon-emoji");
            assert!(rt.find("roles/icon-picker").is_some());
            click(&mut rt, "roles/icon-emoji-3");
            assert!(rt.find("roles/icon-picker").is_none(), "closes once one is picked");
            assert_eq!(draft(&rt).icon, Some(RoleIcon::Emoji(3)));
            assert!(rt.find("roles/icon-shown").is_some(), "seen before it's saved");
            assert!(rt.find("roles/save-bar").is_some());
            click(&mut rt, "roles/reset");
            assert!(draft(&rt).icon.is_none() && rt.find("roles/save-bar").is_none());
        }
        assert!(icons_sent(sent()).is_empty());

        rt.update(|s, _| s.set_role_icon(Some(RoleIcon::Emoji(3))));
        settle(&mut rt);
        click(&mut rt, "roles/save");
        assert_eq!(icons_sent(sent()), [Some(RoleIcon::Emoji(3))]);
        // It's over when the server says so, not with any list of roles.
        roles_change(&mut rt, |roles| roles[2].icon = Some(RoleIcon::Emoji(3)));
        assert!(rt.state.servers[0].role_save.is_some());
        says(&mut rt, ServerMsg::RoleUpdateDone { role: ADMIN });
        assert!(rt.state.servers[0].role_save.is_some(), "that's another role");
        says(&mut rt, ServerMsg::RoleUpdateDone { role: MODERATOR });
        assert!(rt.state.servers[0].role_save.is_none() && !draft(&rt).dirty());

        // Taken off again.
        click(&mut rt, "roles/icon-remove");
        assert!(draft(&rt).dirty());
        click(&mut rt, "roles/save");
        assert_eq!(icons_sent(sent()), [None]);
    }

    #[test]
    fn a_refused_icon_is_unsaved_again_with_why() {
        let (mut rt, mut sent) = window(crate::role_icon_none, PAGE);
        rt.update(|s, _| s.set_role_icon(Some(RoleIcon::Emoji(1))));
        settle(&mut rt);
        click(&mut rt, "roles/save");
        assert!(!draft(&rt).dirty());
        says(&mut rt, ServerMsg::Error { message: "no".into() });
        says(&mut rt, ServerMsg::RoleUpdateDone { role: MODERATOR });
        assert!(draft(&rt).dirty() && draft(&rt).icon == Some(RoleIcon::Emoji(1)));
        assert!(rt.find("server-settings/notice").is_some());
        sent();
        click(&mut rt, "roles/save");
        assert_eq!(icons_sent(sent()), [Some(RoleIcon::Emoji(1))], "it can be tried again");
    }

    #[test]
    fn an_upload_is_kept_for_the_server_and_saved_like_an_emoji() {
        let (mut rt, mut sent) = window(crate::role_icon_none, PAGE);
        let png = crate::sunset_png(40, 40);
        let hash = fireside_proto::image::hash(&png);
        let pick = |rt: &mut Runtime<State>, bytes: Vec<u8>| {
            click(rt, "roles/icon-upload");
            rt.resolve_file_dialog_handles(Some(vec![FileHandle::from_bytes("crest.png", bytes)])).unwrap();
            settle(rt);
        };
        pick(&mut rt, png.clone());
        assert_eq!(draft(&rt).icon, Some(RoleIcon::Image(hash)));
        let commands = sent();
        assert!(
            commands.iter().any(|c| matches!(c, Command::StoreImage(b) if *b == png)),
            "the server will ask for it"
        );
        assert!(icons_sent(commands).is_empty());
        click(&mut rt, "roles/save");
        assert_eq!(icons_sent(sent()), [Some(RoleIcon::Image(hash))]);

        // Not a picture: says so, and changes nothing.
        pick(&mut rt, b"nothing to see".to_vec());
        assert!(rt.state.error.as_deref().is_some_and(|e| e.contains("Can't use that picture")));
        assert_eq!(draft(&rt).icon, Some(RoleIcon::Image(hash)));

        // Too large a file is made to fit.
        let large = noise(700);
        assert!(large.len() > role_icon::MAX_ICON_BYTES);
        pick(&mut rt, large);
        let stored = sent().into_iter().find_map(|c| if let Command::StoreImage(b) = c { Some(b) } else { None });
        let stored = stored.expect("a smaller picture");
        assert!(stored.len() <= role_icon::MAX_ICON_BYTES);
        assert_eq!(draft(&rt).icon, Some(RoleIcon::Image(fireside_proto::image::hash(&stored))));
    }

    /// A picture that doesn't compress, `side` pixels across.
    fn noise(side: u32) -> Vec<u8> {
        let mut x = 1u32;
        let rgba: Vec<u8> = (0..side * side * 4)
            .map(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (x >> 24) as u8
            })
            .collect();
        rune::encode_png_rgba8(side, side, &rgba).unwrap()
    }

    #[test]
    fn a_picture_picked_for_one_role_doesnt_land_on_another() {
        let (mut rt, _) = window(crate::role_icon_none, PAGE);
        click(&mut rt, "roles/icon-upload");
        rt.update(|s, _| s.select_role(MEMBER));
        let file = FileHandle::from_bytes("crest.png", crate::sunset_png(40, 40));
        rt.resolve_file_dialog_handles(Some(vec![file])).unwrap();
        settle(&mut rt);
        assert_eq!(draft(&rt).icon, Some(RoleIcon::Emoji(2)), "the one it has");
        assert!(!draft(&rt).dirty());
    }

    #[test]
    fn the_picker_closes_without_choosing() {
        let (mut rt, _) = window(crate::role_icon_none, PAGE);
        click(&mut rt, "roles/icon-emoji");
        rt.key(KeyEvent { key: Key::Escape, mods: Mods::default() });
        settle(&mut rt);
        assert!(rt.find("roles/icon-picker").is_none(), "Escape");
        click(&mut rt, "roles/icon-emoji");
        let grid = place(&rt, "roles/icon-picker").unwrap();
        rt.pointer_down(grid[2] + 60.0, grid[3] + 60.0);
        rt.pointer_up(grid[2] + 60.0, grid[3] + 60.0);
        settle(&mut rt);
        assert!(rt.find("roles/icon-picker").is_none(), "a press outside");
        assert!(!draft(&rt).dirty());
        // Leaving the page or losing the role closes it for good.
        click(&mut rt, "roles/icon-emoji");
        rt.update(|s, _| s.select_role(MEMBER));
        settle(&mut rt);
        assert!(rt.find("roles/icon-picker").is_none());
    }

    #[test]
    fn someone_elses_changes_come_in_and_yours_stay() {
        let (mut rt, _) = window(crate::role_icon_upload, PAGE);
        roles_change(&mut rt, |roles| roles[2].icon = Some(RoleIcon::Emoji(1)));
        assert!(!draft(&rt).dirty() && draft(&rt).icon == Some(RoleIcon::Emoji(1)));
        // An unsaved name is no reason not to.
        rt.update(|s, _| s.toggle_role_mentionable());
        roles_change(&mut rt, |roles| roles[2].icon = None);
        assert!(draft(&rt).icon.is_none() && draft(&rt).dirty());
        rt.update(|s, _| s.set_role_icon(Some(RoleIcon::Emoji(2))));
        roles_change(&mut rt, |roles| roles[2].icon = Some(RoleIcon::Emoji(3)));
        assert_eq!(draft(&rt).icon, Some(RoleIcon::Emoji(2)));
        // The emoji picked is deleted before it's saved.
        let disabled = |rt: &Runtime<State>| rt.find_all_by_role("button", "Save changes")[0].disabled;
        assert!(!disabled(&rt));
        info_changes(&mut rt, |i| i.emoji.retain(|e| e.id != 2));
        assert!(disabled(&rt) && rt.state.servers[0].refuses(draft(&rt)).unwrap().contains("deleted"));
        click(&mut rt, "roles/icon-remove");
        assert!(!disabled(&rt));
    }

    #[test]
    fn only_who_may_edit_the_role_on_a_server_that_has_icons_can_set_one() {
        let offered = |rt: &Runtime<State>| rt.find("roles/icon-upload").is_some();
        let (mut rt, mut sent) = window(crate::role_icon_picker, PAGE);
        assert!(offered(&rt) && rt.find("roles/icon-picker").is_some());
        // An older server: nothing to choose, and an icon is no unsaved change.
        rt.update(|s, _| {
            s.servers[0].protocol = role_icon::SINCE - 1;
            s.servers[0].roles.iter_mut().for_each(|r| r.icon = None);
            s.select_role(MEMBER);
            s.toggle_role_icon_picker();
        });
        settle(&mut rt);
        assert!(!offered(&rt) && rt.find("roles/icon-picker").is_none());
        assert!(rt.find("roles/name").is_some());
        sent();
        rt.update(|s, _| {
            s.toggle_role_mentionable();
            s.save_role();
        });
        let asked = sent().into_iter().filter(|c| matches!(c, Command::Send { msg: ClientMsg::FetchUser { .. }, .. }));
        assert_eq!(asked.count(), 1, "it has no other way to say the save is over");

        // Someone who's outranked sees it, and can't change it.
        let (mut rt, _) = window(crate::role_icon_picker, PAGE);
        roles_change(&mut rt, |roles| roles[3].permissions = Permissions::MANAGE_ROLES);
        rt.update(|s, _| {
            let me = s.servers[0].users.iter_mut().find(|u| u.session == 1).unwrap();
            me.roles = vec![MEMBER];
        });
        settle(&mut rt);
        assert!(offered(&rt) && rt.find("roles/icon-picker").is_none() && rt.find("roles/icon-remove").is_none());
        rt.click("roles/icon-emoji");
        settle(&mut rt);
        assert!(rt.find("roles/icon-picker").is_none());

        // No emoji to choose from: uploading still works.
        let (mut rt, _) = window(crate::role_icon_none, PAGE);
        info_changes(&mut rt, |i| i.emoji.clear());
        let choose = rt.find_all_by_role("button", "Choose emoji");
        assert!(choose[0].disabled && !rt.find_all_by_role("button", "Upload image")[0].disabled);
    }
}
