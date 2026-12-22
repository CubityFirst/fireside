//! Server settings → Roles: the role list on the left, the selected role's editor on the right.

use fireside_proto::perms::{GROUPS, Hierarchy, PermissionInfo};
use fireside_proto::{MAX_ROLE_NAME_CHARS, MAX_ROLES, PERMISSIONS, Permissions, Role, RoleColor};
use rune::{Color, El, col, el, icon, row, text};

use super::settings::card;
use super::widgets::{Kind, button, field, icon_button, input, separator, switch};
use crate::icons;
use crate::state::{RoleEditor, Server, ServerForm, State};
use crate::theme::{self, Palette};

/// Colour presets: bright enough to read on the dark greys, distinct from each other.
pub const SWATCHES: [RoleColor; 12] = [
    0xE8B04B, // gold
    0xE67E22, // orange
    0xE5534B, // red
    0xE0609A, // pink
    0xB07CE8, // purple
    0x7C8CF0, // indigo
    0x4FA3E8, // blue
    0x3EC1C9, // teal
    0x4CC38A, // green
    0x9BC94A, // lime
    0xA8A29E, // stone
    0x6B7FA0, // slate
];

pub fn page(server: &Server, form: &ServerForm, p: &Palette) -> El {
    let hierarchy = server.hierarchy();
    let editor = match form.role.as_ref().and_then(|r| server.role(r.id).map(|role| (r, role))) {
        Some((editor, role)) => role_editor(server, &hierarchy, role, editor, p),
        None => card(p).child(text("Pick a role to edit it.").font(theme::BODY).color(p.faint)),
    };
    row()
        .key("roles")
        .w_full()
        .gap(16.0)
        .child(role_list(server, &hierarchy, form, p))
        .child(col().key("roles/editor").grow(1.0).shrink().gap(16.0).child(editor))
}

/// A role's colour as a dot, or a hollow ring when it has none.
fn dot(color: Option<RoleColor>, size: f32, p: &Palette) -> El {
    let d = el().size(size, size).radius(size / 2.0);
    match color {
        Some(c) => d.fill(Color::srgb(c)),
        None => d.border(1.5, p.faint),
    }
}

// ---------------------------------------------------------------------------------------------
// List

fn role_list(server: &Server, hierarchy: &Hierarchy, form: &ServerForm, p: &Palette) -> El {
    let selected = form.role.as_ref().map(|r| r.id);
    let roles = server.sorted_roles();
    let full = server.roles.len() >= MAX_ROLES;
    // The owner may be here without the permission. A new role goes in at the bottom, which you'd
    // have to outrank to manage it.
    let blocked = if !hierarchy.perms.has(Permissions::MANAGE_ROLES) {
        Some("Creating roles needs the Manage roles permission".to_owned())
    } else if hierarchy.top < 1 {
        Some("You need a role above @everyone to create roles".to_owned())
    } else {
        full.then(|| format!("A server can have {MAX_ROLES} roles at most."))
    };
    let mut list = col()
        .key("roles/list")
        .w(208.0)
        .padding(8.0)
        .gap(2.0)
        .radius(12.0)
        .fill(p.sidebar)
        .self_start()
        .sticky_top(12.0)
        .child(
            button("roles/create", "Create role", Kind::Secondary, p)
                .w_full()
                .disabled(blocked.is_some())
                .dim(if blocked.is_some() { 0.5 } else { 1.0 })
                .help(blocked.unwrap_or_else(|| "Adds a role just above @everyone".to_owned()))
                .on_press(|s: &mut State| s.create_role()),
        )
        .child(
            text(format!("Roles — {}", roles.len()).to_uppercase())
                .font(theme::SECTION)
                .color(p.faint)
                .px(8.0)
                .pt(12.0)
                .pb(4.0),
        );
    for role in roles {
        if role.is_everyone() {
            list = list.child(separator(p).my(6.0));
        }
        let id = role.id;
        let is_selected = selected == Some(id);
        let locked = !server.may_edit_role(role);
        let mut r = row()
            .key(format!("roles/role-{id}"))
            .role("tab")
            .label(role.name.clone())
            .w_full()
            .h(34.0)
            .px(10.0)
            .gap(10.0)
            .center_y()
            .radius(6.0)
            .fill(if is_selected { p.selected } else { Color::TRANSPARENT })
            .hover_fill(if is_selected { p.selected } else { p.hover })
            .child(dot(role.color, 12.0, p))
            .child(
                text(role.name.clone())
                    .font(theme::BODY)
                    .color(if is_selected { p.text } else { p.muted })
                    .single_line()
                    .grow(1.0)
                    .shrink(),
            )
            .on_press(move |s: &mut State| s.select_role(id));
        if locked {
            r = r.child(icon(&icons::LOCK, 14.0).color(p.faint)).help("Ranked at or above your highest role");
        }
        list = list.child(r);
    }
    list
}

// ---------------------------------------------------------------------------------------------
// Editor

fn role_editor(server: &Server, hierarchy: &Hierarchy, role: &Role, form: &RoleEditor, p: &Palette) -> El {
    let editable = server.may_edit_role(role);
    let everyone = role.is_everyone();
    let mut out = col()
        .key(format!("roles/editor-{}", role.id))
        .w_full()
        .gap(16.0)
        .child(header(server, hierarchy, role, form, p));
    if !editable {
        out = out.child(notice(
            &icons::LOCK,
            "This role is ranked at or above your highest role, so you can't change it.",
            p.muted,
            p,
        ));
    }
    if !everyone {
        out = out.child(display(form, editable, p));
    }
    out = out.child(permissions(server, form, editable, p));
    // On a role that's locked now too, for changes made before it was.
    if form.dirty() {
        out = out.child(save_bar(form, server.role_save.is_some(), server.refuses(form), p));
    }
    out
}

fn notice(glyph: &'static rune::Icon, message: &str, color: Color, p: &Palette) -> El {
    row()
        .w_full()
        .px(14.0)
        .py(10.0)
        .gap(10.0)
        .center_y()
        .radius(10.0)
        .fill(p.surface)
        .child(icon(glyph, 16.0).color(color))
        .child(text(message.to_owned()).font(theme::LABEL).color(color).grow(1.0).shrink().wrap())
}

/// Name, colour and member count, with reorder and delete.
fn header(server: &Server, hierarchy: &Hierarchy, role: &Role, form: &RoleEditor, p: &Palette) -> El {
    let id = role.id;
    let everyone = role.is_everyone();
    let members =
        if everyone { server.people().len() } else { server.people().iter().filter(|u| u.roles.contains(&id)).count() };
    let detail = if everyone {
        format!("Every member has this role · {members} online")
    } else {
        format!("{members} online with this role{}", if role.hoist { " · shown separately" } else { "" })
    };
    // Live preview of the colour being edited.
    let color = form.parsed_color().unwrap_or(role.color);
    let mut head = row().w_full().gap(12.0).center_y().child(dot(color, 18.0, p)).child(
        col()
            .grow(1.0)
            .shrink()
            .gap(2.0)
            .child(text(role.name.clone()).font(theme::HEADING).color(color.map_or(p.text, Color::srgb)).single_line())
            .child(text(detail).font(theme::LABEL).color(p.faint).single_line()),
    );
    // Moving and deleting go by rank for everyone, the owner included.
    if !everyone && hierarchy.may_edit_role(role, false) {
        let ranked: Vec<&Role> = server.sorted_roles().into_iter().filter(|r| !r.is_everyone()).collect();
        let i = ranked.iter().position(|r| r.id == id);
        let above = i.and_then(|i| i.checked_sub(1)).and_then(|i| ranked.get(i));
        let below = i.and_then(|i| ranked.get(i + 1));
        // Strictly below your top role, both where it is and where it goes (the server's rule),
        // so nobody can lift a role of theirs above someone of equal rank.
        let movable = role.position < hierarchy.top;
        let below = below.filter(|_| movable);
        let up_ok = movable && above.is_some_and(|r| r.position < hierarchy.top);
        let up = icon_button("roles/move-up", &icons::CHEVRON_DOWN, "Move up", p.muted, p).disabled(!up_ok);
        let up = if up_ok { up.on_press(move |s: &mut State| s.move_role(id, true)) } else { up.dim(0.35) };
        let down =
            icon_button("roles/move-down", &icons::CHEVRON_DOWN, "Move down", p.muted, p).disabled(below.is_none());
        let down =
            if below.is_some() { down.on_press(move |s: &mut State| s.move_role(id, false)) } else { down.dim(0.35) };
        head = head.child(up.rotate(std::f32::consts::PI)).child(down).child(
            icon_button("roles/delete", &icons::TRASH, "Delete role", p.danger, p)
                .on_press(move |s: &mut State| s.confirm_delete_role(id)),
        );
    }
    card(p).child(head)
}

fn display(form: &RoleEditor, editable: bool, p: &Palette) -> El {
    let mut name = input(&form.name, "roles/name", "Role name", "Role name", p);
    name = if editable { name.on_edit(|s: &mut State| &mut s.role_mut().name) } else { name.disabled(true) };
    let name_ok = fireside_proto::clean_name(&form.name.text, MAX_ROLE_NAME_CHARS).is_some();
    let name_hint = (!name_ok).then(|| format!("1 to {MAX_ROLE_NAME_CHARS} characters."));

    let current = form.parsed_color();
    let mut swatches = row().gap(6.0).center_y().child(swatch(None, current == Some(None), editable, p));
    for c in SWATCHES {
        swatches = swatches.child(swatch(Some(c), current == Some(Some(c)), editable, p));
    }
    let mut hex = input(&form.color, "roles/color", "Colour", "#RRGGBB", p).w(120.0);
    hex = if editable { hex.on_edit(|s: &mut State| &mut s.role_mut().color) } else { hex.disabled(true) };
    let hex_row = row().gap(10.0).center_y().child(hex).child(
        text(if current.is_some() { "Or any hex colour." } else { "Use #RRGGBB, or leave it blank." })
            .font(theme::LABEL)
            .color(if current.is_some() { p.faint } else { p.danger }),
    );
    let colour = col().w_full().gap(10.0).child(swatches).child(hex_row);

    let hoist = row()
        .key("roles/hoist")
        .role("switch")
        .label("Display separately in the member list")
        .w_full()
        .gap(12.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(2.0)
                .child(text("Display separately in the member list").font(theme::BODY).color(p.text).wrap())
                .child(
                    text("Members with this role get their own section, under the role's name.")
                        .font(theme::LABEL)
                        .color(p.faint)
                        .wrap(),
                ),
        )
        .child(switch(form.hoist, p));
    let hoist = if editable { hoist.on_press(|s: &mut State| s.toggle_role_hoist()) } else { hoist.disabled(true) };

    let mention = row()
        .key("roles/mentionable")
        .role("switch")
        .label("Allow anyone to @mention this role")
        .w_full()
        .gap(12.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(2.0)
                .child(text("Allow anyone to @mention this role").font(theme::BODY).color(p.text).wrap())
                .child(
                    text(format!(
                        "@{} pings everyone with the role. People who can mention @everyone can always ping it.",
                        form.name.text.trim()
                    ))
                    .font(theme::LABEL)
                    .color(p.faint)
                    .wrap(),
                ),
        )
        .child(switch(form.mentionable, p));
    let mention =
        if editable { mention.on_press(|s: &mut State| s.toggle_role_mentionable()) } else { mention.disabled(true) };

    let body = card(p)
        .child(field("Role name", name_hint.as_deref(), name, p))
        .child(field("Colour", Some("Members show in the colour of their highest coloured role."), colour, p))
        .child(hoist)
        .child(mention);
    if editable { body } else { body.dim(0.6) }
}

fn swatch(color: Option<RoleColor>, selected: bool, editable: bool, p: &Palette) -> El {
    let label = color.map_or("No colour".to_owned(), crate::state::color_hex);
    let mut s = el()
        .key(format!("roles/swatch-{}", color.map_or("none".into(), crate::state::color_hex)))
        .role("radio")
        .label(label.clone())
        .help(label)
        .size(22.0, 22.0)
        .radius(11.0)
        .center()
        .checked(selected);
    s = match color {
        Some(c) => s.fill(Color::srgb(c)),
        // A hollow ring with a slash: no colour.
        None => s.border(1.5, p.faint).child(el().w(14.0).h(1.5).fill(p.faint).rotate(-std::f32::consts::FRAC_PI_4)),
    };
    if selected {
        s = s.outline(2.0, 2.0, p.text);
    }
    if editable { s.on_press(move |st: &mut State| st.set_role_color(color)) } else { s.disabled(true) }
}

// ---------------------------------------------------------------------------------------------
// Permissions

/// How one permission shows on the role being edited.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PermState {
    Off,
    On,
    /// On because of a parent: the parent's label.
    Implied(&'static str),
}

fn perm_state(raw: Permissions, info: &PermissionInfo) -> PermState {
    let admin = raw.has(Permissions::ADMINISTRATOR);
    if info.perm != Permissions::ADMINISTRATOR && admin {
        return PermState::Implied("Administrator");
    }
    if let Some(parent) = info.parent.filter(|p| raw.has(*p)) {
        let label = fireside_proto::perms::permission_info(parent).map_or("its group", |i| i.label);
        return PermState::Implied(label);
    }
    if raw.has(info.perm) { PermState::On } else { PermState::Off }
}

impl Server {
    /// `info`, described as this server takes it.
    pub fn describe_permission<'a>(&self, info: &'a PermissionInfo) -> &'a PermissionInfo {
        let older = [self.older_reactions_permission(), self.older_emoji_permission()];
        older.into_iter().flatten().find(|o| o.perm == info.perm).unwrap_or(info)
    }
}

fn permissions(server: &Server, form: &RoleEditor, editable: bool, p: &Palette) -> El {
    let hidden = server.unsupported_permissions();
    let raw = form.permissions;
    let row_for = |info: &PermissionInfo, child: bool| {
        let info = server.describe_permission(info);
        // A switch you've flipped can always go back.
        let usable = server.may_add_permissions(info.perm) || form.flipped(info.perm);
        perm_row(info, perm_state(raw, info), editable && usable, child, p)
    };
    let mut body =
        card(p).gap(4.0).child(text("Permissions".to_uppercase()).font(theme::SECTION).color(p.muted).pb(4.0));
    let admin = &PERMISSIONS[0];
    debug_assert_eq!(admin.perm, Permissions::ADMINISTRATOR);
    body = body.child(row_for(admin, false));
    if raw.has(Permissions::ADMINISTRATOR) {
        body = body.child(notice(
            &icons::WARNING,
            "Administrators have every permission, including ones added in later versions, and can manage every role below this one.",
            p.warn,
            p,
        ));
    }
    for group in GROUPS {
        body = body.child(separator(p).my(8.0)).child(row_for(group, false));
        for child in PERMISSIONS.iter().filter(|i| i.parent == Some(group.perm) && !hidden.has(i.perm)) {
            body = body.child(row_for(child, true));
        }
    }
    body = body
        .child(separator(p).my(8.0))
        .child(text("General".to_uppercase()).font(theme::SECTION).color(p.faint).py(6.0));
    for base in PERMISSIONS.iter().filter(|i| !i.is_parent && i.parent.is_none() && !hidden.has(i.perm)) {
        body = body.child(row_for(base, false));
    }
    body
}

/// One permission: label, description and switch. Children of a group are indented under it.
fn perm_row(info: &PermissionInfo, state: PermState, grantable: bool, child: bool, p: &Palette) -> El {
    let perm = info.perm;
    let on = state != PermState::Off;
    let implied = matches!(state, PermState::Implied(_));
    let mut words = col()
        .grow(1.0)
        .shrink()
        .gap(2.0)
        .child(
            text(info.label.to_owned())
                .font(if info.is_parent { theme::TITLE } else { theme::BODY })
                .color(p.text)
                .wrap(),
        )
        .child(text(description(info)).font(theme::LABEL).color(p.faint).w_full().wrap());
    if let PermState::Implied(by) = state {
        words = words.child(
            row()
                .gap(4.0)
                .center_y()
                .child(icon(&icons::CHECK, 13.0).color(p.accent))
                .child(text(format!("Granted by {by}")).font(theme::LABEL).color(p.accent)),
        );
    } else if !grantable {
        words = words.child(text("You don't have this permission yourself.").font(theme::LABEL).color(p.faint));
    }
    let mut track = switch(on, p);
    if implied {
        track = track.dim(0.45);
    }
    let usable = grantable && !implied;
    let mut r = row()
        .key(format!("roles/perm-{}", info.key))
        .role("switch")
        .label(info.label.to_owned())
        .checked(on)
        .w_full()
        .py(8.0)
        .px(10.0)
        .gap(14.0)
        .center_y()
        .radius(8.0)
        .child(words)
        .child(track);
    r = if usable {
        r.hover_fill(p.hover).on_press(move |s: &mut State| s.toggle_role_permission(perm))
    } else {
        let r = r.disabled(true);
        if grantable { r } else { r.dim(0.55) }
    };
    if child {
        // Indented under its group, with a rule tying the children together.
        r = row().w_full().pl(10.0).child(r.border_sides([0.0, 0.0, 0.0, 2.0], p.separator).radius(0.0).pl(18.0));
    }
    r
}

/// The table's description, made explicit for group parents.
fn description(info: &PermissionInfo) -> String {
    if info.is_parent && info.perm != Permissions::ADMINISTRATOR {
        format!("Grants every {} permission below, including ones added later.", info.label.to_lowercase())
    } else {
        info.description.to_owned()
    }
}

/// `refused` says why the changes can't be saved, if they can't. While another save is on its way
/// (`saving`) they have to wait for it.
fn save_bar(form: &RoleEditor, saving: bool, refused: Option<String>, p: &Palette) -> El {
    let valid = refused.is_none()
        && !saving
        && form.parsed_color().is_some()
        && (form.base.is_everyone() || fireside_proto::clean_name(&form.name.text, MAX_ROLE_NAME_CHARS).is_some());
    let color = if refused.is_some() { p.warn } else { p.text };
    let mut save = button("roles/save", "Save changes", Kind::Primary, p);
    save = if valid { save.on_press(|s: &mut State| s.save_role()) } else { save.disabled(true).dim(0.5) };
    row()
        .key("roles/save-bar")
        .w_full()
        .px(16.0)
        .py(10.0)
        .gap(10.0)
        .center_y()
        .radius(10.0)
        .fill(p.chrome)
        .border(1.0, p.separator)
        .shadow(6.0, 18.0, Color::BLACK.alpha(0.3))
        .sticky_bottom(12.0)
        .child(
            text(refused.unwrap_or_else(|| "Careful, you have unsaved changes.".to_owned()))
                .key("roles/save-hint")
                .font(theme::LABEL)
                .color(color)
                .grow(1.0)
                .shrink()
                .wrap(),
        )
        .child(button("roles/reset", "Reset", Kind::Ghost, p).on_press(|s: &mut State| s.reset_role()))
        .child(save)
}

#[cfg(test)]
mod tests {
    use rune::{Env, Runtime};

    /// A server from before reactions has no Add reactions to grant, and likewise for webhooks.
    #[test]
    fn newer_permissions_show_only_on_servers_that_have_them() {
        let shown = |key: &str, protocol: u32| {
            let mut s = crate::offline_state();
            crate::roles(&mut s);
            s.servers[0].protocol = protocol;
            let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 780.0), Env::new(true, 1.0));
            rt.frame(0.0);
            assert!(rt.find("roles/perm-send_messages").is_some());
            rt.find(key).is_some()
        };
        for (key, since) in [
            ("roles/perm-add_reactions", fireside_proto::reaction::SINCE),
            ("roles/perm-manage_webhooks", fireside_proto::integration::SINCE),
        ] {
            assert!(shown(key, since), "{key}");
            assert!(!shown(key, since - 1), "{key}");
        }
    }

    /// The permission is described as the server on screen takes it, in roles and in a channel.
    #[test]
    fn add_new_reactions_says_what_it_does_on_this_server() {
        use fireside_proto::reaction::JOIN_SINCE;
        let text = |scene: fn(&mut crate::state::State), protocol: u32, key: &str| {
            let mut s = crate::offline_state();
            scene(&mut s);
            s.servers[0].protocol = protocol;
            let mut rt = Runtime::new(s, crate::ui::view, (1240.0, 2400.0), Env::new(true, 1.0));
            rt.frame(0.0);
            assert!(rt.find(key).is_some(), "{key}");
            format!("{:?}", rt.accessibility_tree())
        };
        let bit = fireside_proto::Permissions::ADD_REACTIONS.0.trailing_zeros();
        let row = format!("perms/perm-{bit}");
        type Scene = fn(&mut crate::state::State);
        for (scene, key) in [(crate::roles as Scene, "roles/perm-add_reactions"), (crate::channel_perms, &row)] {
            let now = text(scene, JOIN_SINCE, key);
            assert!(now.contains("Add new reactions") && now.contains("can still join"), "{key}");
            let older = text(scene, JOIN_SINCE - 1, key);
            assert!(!older.contains("Add new reactions") && older.contains("older version"), "{key}");
        }
    }
}
