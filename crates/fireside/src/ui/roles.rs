//! Server settings → Roles: the role list on the left, the selected role's editor on the right.
//! The editor puts the role's details beside its permissions where there's room for both.

use fireside_proto::perms::{GROUPS, Hierarchy, PermissionInfo};
use fireside_proto::{MAX_ROLE_NAME_CHARS, MAX_ROLES, PERMISSIONS, Permissions, Role, RoleColor, role_color};
use rune::{Color, El, ScrollSpec, col, el, icon, row, text};

use super::settings::card;
use super::widgets::{Kind, button, field, icon_button, input, separator, switch};
use super::{names, role_icon};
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

/// The page stops growing here, so a switch never ends up far from what it's for.
pub const MAX_W: f32 = 1320.0;
/// The role list's width, and the least it gives the editor room down to.
const LIST_W: f32 = 232.0;
const LIST_MIN_W: f32 = 168.0;
/// The editor's columns stand side by side while both get at least this much. The details' fits
/// every swatch on one line.
const DETAILS_W: f32 = 394.0;
const PERMISSIONS_W: f32 = 400.0;
/// The most room the save bar's message takes; a longer one scrolls.
const MESSAGE_MAX_H: f32 = 100.0;

impl State {
    /// Gives the role being edited a second colour to go on from, easy to tell from the first, and
    /// a first if it has none.
    fn start_role_gradient(&mut self) {
        let Some(start) = self.role_form().map(|r| r.parsed_color().flatten()) else { return };
        let start = start.unwrap_or(SWATCHES[0]);
        let i = (0..SWATCHES.len()).min_by_key(|&i| distance(SWATCHES[i], start)).unwrap_or(0);
        self.set_role_color(Some(start));
        self.set_role_color_end(Some(SWATCHES[(i + 4) % SWATCHES.len()]));
    }
}

/// How different two colours are: the square of how far apart they are.
fn distance(a: RoleColor, b: RoleColor) -> u32 {
    a.to_be_bytes().iter().zip(b.to_be_bytes()).map(|(a, b)| u32::from(a.abs_diff(b)).pow(2)).sum()
}

pub fn page(s: &State, server: &Server, form: &ServerForm, p: &Palette) -> El {
    let hierarchy = server.hierarchy();
    let editor = match form.role.as_ref().and_then(|r| server.role(r.id).map(|role| (r, role))) {
        Some((editor, role)) => role_editor(s, server, &hierarchy, role, editor, p),
        None => card(p).child(text("Pick a role to edit it.").font(theme::BODY).color(p.faint)),
    };
    columns(role_list(server, &hierarchy, form, p), editor).key("roles")
}

/// The role list's column, then the editor's.
fn columns(list: El, editor: El) -> El {
    let list = list.flex_basis(LIST_W).min_w(LIST_MIN_W).shrink().px(8.0);
    row().w_full().gap(16.0).child(list).child(col().grow(1.0).shrink().flex_basis(500.0).child(editor))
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
        .py(8.0)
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
            .child(names::dot(role.name_color(), 12.0, p))
            .child(
                text(role.name.clone())
                    .font(theme::BODY)
                    .color(if is_selected { p.text } else { p.muted })
                    .grow(1.0)
                    .truncate_fade(),
            )
            .on_press(move |s: &mut State| s.select_role(id));
        // The name too, which may not fit.
        r = if locked {
            r.child(icon(&icons::LOCK, 14.0).color(p.faint))
                .help(format!("{}: ranked at or above your highest role", role.name))
        } else {
            r.help(role.name.clone())
        };
        list = list.child(r);
    }
    list
}

// ---------------------------------------------------------------------------------------------
// Editor

fn role_editor(s: &State, server: &Server, hierarchy: &Hierarchy, role: &Role, form: &RoleEditor, p: &Palette) -> El {
    let editable = server.may_edit_role(role);
    let everyone = role.is_everyone();
    let mut details = col()
        .key("roles/details")
        .grow(1.0)
        .shrink()
        .flex_basis(DETAILS_W)
        .gap(16.0)
        .child(header(s, server, hierarchy, role, form, p));
    if !editable {
        details = details.child(notice(
            &icons::LOCK,
            "This role is ranked at or above your highest role, so you can't change it.",
            p.muted,
            p,
        ));
    }
    if !everyone {
        details = details.child(display(s, server, form, editable, p));
    }
    // Permissions go under the details when they don't fit beside them.
    let permissions =
        permissions(server, form, editable, p).key("roles/permissions").grow(3.0).shrink().flex_basis(PERMISSIONS_W);
    col()
        .key(format!("roles/editor-{}", role.id))
        .w_full()
        .child(row().w_full().flex_wrap().items_start().gap(16.0).child(details).child(permissions))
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

/// Name, colour, icon and member count, with reorder and delete.
fn header(s: &State, server: &Server, hierarchy: &Hierarchy, role: &Role, form: &RoleEditor, p: &Palette) -> El {
    let id = role.id;
    let everyone = role.is_everyone();
    let members =
        if everyone { server.people().len() } else { server.people().iter().filter(|u| u.roles.contains(&id)).count() };
    let detail = if everyone {
        format!("Every member has this role · {members} online")
    } else {
        format!("{members} online with this role{}", if role.hoist { " · shown separately" } else { "" })
    };
    // Live preview of the colour and icon being edited.
    let color = form.name_color().unwrap_or(role.name_color());
    // It wraps, and a gradient goes across all its lines.
    let name = names::painted(text(role.name.clone()).font(theme::HEADING), color, p.text).wrap_anywhere();
    let name = row().child(name.shrink());
    let dot = names::dot(color, 18.0, p);
    let title = row().grow(1.0).shrink().flex_basis(220.0).gap(12.0).center_y().child(dot).child(
        col()
            .grow(1.0)
            .shrink()
            .gap(2.0)
            .child(role_icon::after(name, role_icon::preview(s, server, form)))
            .child(text(detail).font(theme::LABEL).color(p.faint).wrap()),
    );
    // The buttons take a line of their own where the name would get too little room.
    let mut head = row().w_full().flex_wrap().gap(12.0).center_y().justify_end().child(title);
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
        let delete = icon_button("roles/delete", &icons::TRASH, "Delete role", p.danger, p)
            .on_press(move |s: &mut State| s.confirm_delete_role(id));
        head = head.child(row().gap(12.0).child(up.rotate(std::f32::consts::PI)).child(down).child(delete));
    }
    card(p).child(head)
}

fn display(s: &State, server: &Server, form: &RoleEditor, editable: bool, p: &Palette) -> El {
    let mut name = input(&form.name, "roles/name", "Role name", "Role name", p);
    name = if editable { name.on_edit(|s: &mut State| &mut s.role_mut().name) } else { name.disabled(true) };
    let name_ok = fireside_proto::clean_name(&form.name.text, MAX_ROLE_NAME_CHARS).is_some();
    let name_hint = (!name_ok).then(|| format!("1 to {MAX_ROLE_NAME_CHARS} characters."));

    let colour = colour(server, form, editable, p);

    let hoist = row()
        .key("roles/hoist")
        .role("switch")
        .label("Display separately in the member list")
        .checked(form.hoist)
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
        .checked(form.mentionable)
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
                    .wrap_anywhere(),
                ),
        )
        .child(switch(form.mentionable, p));
    let mention =
        if editable { mention.on_press(|s: &mut State| s.toggle_role_mentionable()) } else { mention.disabled(true) };

    let mut body = card(p).child(field("Role name", name_hint.as_deref(), name, p)).child(field(
        "Colour",
        Some("Members show in the colour of their highest coloured role."),
        colour,
        p,
    ));
    if server.supports(fireside_proto::role_icon::SINCE) {
        body = body.child(role_icon::editor(s, server, form, editable, p));
    }
    let body = body.child(hoist).child(mention);
    if editable { body } else { body.dim(0.6) }
}

/// The role's colour, and the second one of a gradient or the button that adds it.
fn colour(server: &Server, form: &RoleEditor, editable: bool, p: &Palette) -> El {
    let start = colour_picker(&form.color, false, form.color_end.is_some(), editable, p);
    let mut body = col().w_full().gap(10.0).child(start);
    if !server.supports(role_color::SINCE) {
        return body;
    }
    if let Some(end) = &form.color_end {
        let solid = button("roles/gradient-remove", "Use one colour", Kind::Ghost, p);
        let solid =
            if editable { solid.on_press(|s: &mut State| s.set_role_color_end(None)) } else { solid.disabled(true) };
        let title = text("Fades to").font(theme::BODY).color(p.text).single_line().grow(1.0).shrink();
        body = body
            .child(row().w_full().gap(10.0).center_y().child(title).child(solid))
            .child(colour_picker(end, true, true, editable, p));
    } else {
        let add = button("roles/gradient-add", "Make it a gradient", Kind::Secondary, p);
        let add = if editable { add.on_press(|s: &mut State| s.start_role_gradient()) } else { add.disabled(true) };
        body = body.child(row().w_full().child(add));
    }
    body
}

/// Swatches and a field for one of the role's colours: the second if `end`. The first can be none,
/// which a `gradient` goes back to the default with.
fn colour_picker(edit: &rune::TextEdit, end: bool, gradient: bool, editable: bool, p: &Palette) -> El {
    let current = crate::state::parse_color(&edit.text);
    let mut swatches = row().w_full().flex_wrap().gap(6.0);
    if !end {
        swatches = swatches.child(swatch(None, false, current == Some(None) && !gradient, editable, p));
    }
    for c in SWATCHES {
        swatches = swatches.child(swatch(Some(c), end, current == Some(Some(c)), editable, p));
    }
    let (key, label) = if end { ("roles/color-end", "Second colour") } else { ("roles/color", "Colour") };
    let mut hex = input(edit, key, label, "#RRGGBB", p).w(120.0);
    hex = match (editable, end) {
        (false, _) => hex.disabled(true),
        (true, false) => hex.on_edit(|s: &mut State| &mut s.role_mut().color),
        (true, true) => hex.on_edit(|s: &mut State| s.role_mut().color_end.get_or_insert_default()),
    };
    let ok = current.is_some_and(|c| c.is_some() || !gradient);
    let hint = match (ok, gradient) {
        (true, _) => "Or any hex colour.",
        (false, true) => "A gradient needs two colours. Use #RRGGBB.",
        (false, false) => "Use #RRGGBB, or leave it blank.",
    };
    let hint = text(hint).font(theme::LABEL).color(if ok { p.faint } else { p.danger }).grow(1.0).shrink().wrap();
    col().w_full().gap(10.0).child(swatches).child(row().w_full().gap(10.0).center_y().child(hex).child(hint))
}

/// One preset, for the second colour if `end`.
fn swatch(color: Option<RoleColor>, end: bool, selected: bool, editable: bool, p: &Palette) -> El {
    let label = color.map_or("No colour".to_owned(), crate::state::color_hex);
    let group = if end { "roles/swatch-end" } else { "roles/swatch" };
    let mut s = el()
        .key(format!("{group}-{}", color.map_or("none".into(), crate::state::color_hex)))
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
    if !editable {
        s.disabled(true)
    } else if end {
        s.on_press(move |st: &mut State| st.set_role_color_end(color))
    } else {
        s.on_press(move |st: &mut State| st.set_role_color(color))
    }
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
        words =
            words.child(
                row().w_full().gap(4.0).center_y().child(icon(&icons::CHECK, 13.0).color(p.accent)).child(
                    text(format!("Granted by {by}")).font(theme::LABEL).color(p.accent).grow(1.0).shrink().wrap(),
                ),
            );
    } else if !grantable {
        words = words
            .child(text("You don't have this permission yourself.").font(theme::LABEL).color(p.faint).w_full().wrap());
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

/// Saves or drops the changes to the role being edited, while there are any: also on a role that's
/// locked now, for changes made before it was. Lines up with the editor.
pub fn save_bar(server: &Server, form: &ServerForm, p: &Palette) -> Option<El> {
    let form = form.role.as_ref().filter(|r| r.dirty() && server.role(r.id).is_some())?;
    // Why the changes can't be saved, if they can't. While another save is on its way they have
    // to wait for it.
    let refused = server.refuses(form);
    let valid = refused.is_none()
        && server.role_save.is_none()
        && form.name_color().is_some()
        && (form.base.is_everyone() || fireside_proto::clean_name(&form.name.text, MAX_ROLE_NAME_CHARS).is_some());
    let color = if refused.is_some() { p.warn } else { p.text };
    let mut save = button("roles/save", "Save changes", Kind::Primary, p);
    save = if valid { save.on_press(|s: &mut State| s.save_role()) } else { save.disabled(true).dim(0.5) };
    let message = text(refused.unwrap_or_else(|| "Careful, you have unsaved changes.".to_owned()))
        .key("roles/save-hint")
        .font(theme::LABEL)
        .color(color)
        .w_full()
        .wrap();
    let bar = row()
        .key("roles/save-bar")
        .w_full()
        .flex_wrap()
        .justify_end()
        .px(16.0)
        .py(10.0)
        .gap(10.0)
        .center_y()
        .radius(10.0)
        .fill(p.chrome)
        .border(1.0, p.separator)
        .child(
            col()
                .key("roles/save-message")
                .grow(1.0)
                .shrink()
                .flex_basis(200.0)
                .max_h(MESSAGE_MAX_H)
                .scroll(ScrollSpec::default())
                .scroll_edge_fade(20.0)
                .child(message),
        )
        .child(
            row()
                .gap(10.0)
                .child(button("roles/reset", "Reset", Kind::Ghost, p).on_press(|s: &mut State| s.reset_role()))
                .child(save),
        );
    Some(columns(col(), bar))
}

#[cfg(test)]
mod tests {
    use rune::{Env, Key, KeyEvent, Mods, Runtime};

    type Scene = fn(&mut crate::state::State);

    fn window(scene: Scene, size: (f32, f32)) -> Runtime<crate::state::State> {
        let mut s = crate::offline_state();
        scene(&mut s);
        let mut rt = Runtime::new(s, crate::ui::view, size, Env::new(true, 1.0));
        rt.frame(0.0);
        rt
    }

    /// Where everything with a key is, `[left, top, right, bottom]`.
    fn places(rt: &Runtime<crate::state::State>) -> impl Fn(&str) -> [f32; 4] + use<> {
        let page = rt.elements().into_iter().filter_map(|e| {
            let [x, y, w, h] = e.rect;
            Some((e.key?, [x, y, x + w, y + h]))
        });
        let page: std::collections::HashMap<String, [f32; 4]> = page.collect();
        move |key| *page.get(key).unwrap_or_else(|| panic!("{key} is shown"))
    }

    /// The page fills the window up to its widest, then stays in the middle of it.
    #[test]
    fn the_page_uses_the_windows_width() {
        // The server rail and settings tabs are on the left, the close button on the right.
        let (left, right) = (72.0 + 232.0 + 40.0, 72.0 + 40.0);
        for width in [940.0, 1240.0, 1540.0, 1700.0, 1920.0, 2560.0] {
            let at = places(&window(crate::roles_long, (width, 3000.0)));
            let page = at("roles");
            let margins = (page[0] - left, width - right - page[2]);
            assert!((margins.0 - margins.1).abs() < 1.0, "{width}: {margins:?}");
            let expected = (width - left - right).min(super::MAX_W);
            assert!((page[2] - page[0] - expected).abs() < 1.0, "{width}: {page:?}");

            let (details, permissions) = (at("roles/details"), at("roles/permissions"));
            assert!((permissions[2] - page[2]).abs() < 1.0, "{width}: the editor reaches the edge");
            if width >= 1540.0 {
                assert!(details[2] < permissions[0] && details[1] == permissions[1], "{width}: side by side");
            } else {
                assert!(details[3] < permissions[1] && details[0] == permissions[0], "{width}: one above the other");
            }
            assert!(permissions[2] - permissions[0] < 812.0, "{width}: switches stay near their labels");
        }
    }

    /// Words stay in their card too, whatever the role is called and whoever is looking.
    #[test]
    fn text_fits_in_its_card() {
        for scene in [crate::roles_long as Scene, crate::roles_long_locked, crate::roles_long_refused] {
            for width in [940.0, 1240.0, 1540.0, 1920.0] {
                let rt = window(scene, (width, 3000.0));
                let at = places(&rt);
                let cards = [at("roles/list"), at("roles/details"), at("roles/permissions")];
                let mut seen = 0;
                for e in rt.elements() {
                    let ([x, y, ..], Some([w, _]), Some(words)) = (e.rect, e.text_size, &e.text) else { continue };
                    let inside = |c: &&[f32; 4]| x >= c[0] && x < c[2] && y >= c[1] && y < c[3];
                    let Some(card) = cards.iter().find(inside).filter(|_| !e.truncate) else { continue };
                    seen += 1;
                    assert!(x + w <= card[2] - 8.0, "{width}: {words:?} ends at {} in {card:?}", x + w);
                }
                assert!(seen > 40, "{seen} texts");
            }
        }
    }

    /// Nothing sticks out of its card, down to the smallest window.
    #[test]
    fn everything_fits_in_narrow_windows() {
        for width in [940.0, 1000.0, 1240.0, 1500.0, 1540.0] {
            let rt = window(crate::roles_long, (width, 3000.0));
            let at = places(&rt);
            let within = |key: &str, card: &str, padding: f32| {
                let (inner, outer) = (at(key), at(card));
                let fits = inner[0] >= outer[0] + padding - 0.5 && inner[2] <= outer[2] - padding + 0.5;
                assert!(fits, "{width}: {key} {inner:?} in {card} {outer:?}");
            };
            for color in super::SWATCHES {
                within(&format!("roles/swatch-{}", crate::state::color_hex(color)), "roles/details", 18.0);
            }
            for key in ["roles/name", "roles/hoist", "roles/mentionable", "roles/move-up", "roles/delete"] {
                within(key, "roles/details", 18.0);
            }
            within("roles/perm-ban_members", "roles/permissions", 18.0);
            within("roles/role-2", "roles/list", 8.0);

            // The bar is as wide as the editor. The longest message keeps enough room to read,
            // with the buttons still in the bar.
            let at = places(&window(crate::roles_long_refused, (width, 3000.0)));
            let (bar, message) = (at("roles/save-bar"), at("roles/save-message"));
            let (left, right) = (at("roles/details")[0], at("roles/permissions")[2]);
            assert!((bar[0] - left).abs() < 0.5 && (bar[2] - right).abs() < 0.5, "{width}: {bar:?}");
            assert!(message[2] - message[0] >= 200.0, "{width}: {message:?}");
            for key in ["roles/save-message", "roles/reset", "roles/save"] {
                let e = at(key);
                let fits = e[0] >= bar[0] && e[1] >= bar[1] && e[2] <= bar[2] && e[3] <= bar[3];
                assert!(fits, "{width}: {key} {e:?} in {bar:?}");
            }
        }
    }

    const SMALLEST: (f32, f32) = (940.0, 560.0);

    /// Scrolls the page down by `by`.
    fn scroll(rt: &mut Runtime<crate::state::State>, by: f32) {
        let (x, y) = rt.find("roles/create").unwrap();
        rt.wheel(x, y, -by);
        settle(rt);
    }

    fn settle(rt: &mut Runtime<crate::state::State>) {
        for _ in 0..90 {
            rt.frame(1.0 / 30.0);
        }
    }

    fn press(rt: &mut Runtime<crate::state::State>, key: Key) {
        rt.key(KeyEvent { key, mods: Mods::default() });
        settle(rt);
    }

    fn focused(rt: &Runtime<crate::state::State>) -> Option<String> {
        rt.elements().into_iter().find(|e| e.focused).and_then(|e| e.key)
    }

    /// A message too long for the bar scrolls to its end, and leaves the page most of the window.
    #[test]
    fn the_longest_message_can_be_read_in_the_smallest_window() {
        let mut rt = window(crate::roles_long_refused, SMALLEST);
        let at = places(&rt);
        let (bar, message, hint) = (at("roles/save-bar"), at("roles/save-message"), at("roles/save-hint"));
        assert!(bar[1] - crate::ui::TITLEBAR_HEIGHT > 300.0 && bar[3] < SMALLEST.1, "{bar:?}");
        assert!(hint[1] == message[1] && hint[3] > message[3] + 20.0, "{hint:?} in {message:?}");
        let (x, y) = rt.find("roles/save-message").unwrap();
        rt.wheel(x, y, -1000.0);
        settle(&mut rt);
        let after = places(&rt);
        assert!((after("roles/save-hint")[3] - message[3]).abs() < 0.5, "{:?}", after("roles/save-hint"));
        assert_eq!(after("roles/save-bar"), bar);
        assert_eq!(after("roles/details"), at("roles/details"), "the page stays");
    }

    /// The save bar comes with the first change and goes when it's undone, without moving the
    /// field being typed in or taking its focus.
    #[test]
    fn typing_leaves_the_page_where_it_is() {
        let name = [0.0, 60.0, 150.0, 240.0].map(|by| ("roles/name", by));
        for (field, by) in
            name.into_iter().chain([("roles/color", 0.0), ("roles/color", 150.0), ("roles/color", 375.0)])
        {
            let mut rt = window(crate::roles, SMALLEST);
            scroll(&mut rt, by);
            let before = places(&rt)(field);
            rt.click(field);
            settle(&mut rt);
            for (key, bar) in [(Key::Text("x".into()), true), (Key::Backspace, false), (Key::Text("y".into()), true)] {
                press(&mut rt, key);
                assert_eq!(rt.find("roles/save-bar").is_some(), bar, "{field} {by}");
                assert_eq!(focused(&rt).as_deref(), Some(field), "{by}");
                assert_eq!(places(&rt)(field), before, "{field} {by}");
            }
        }
    }

    /// A field where the save bar goes moves up just enough to stay in view, once.
    #[test]
    fn a_field_the_bar_needs_the_room_of_stays_in_view() {
        for (height, by) in [(530.0, 0.0), (500.0, 0.0), (500.0, 20.0), (460.0, 0.0), (460.0, 30.0)] {
            let mut rt = window(crate::roles, (940.0, height));
            scroll(&mut rt, by);
            let before = places(&rt)("roles/color");
            rt.click("roles/color");
            settle(&mut rt);
            press(&mut rt, Key::Text("x".into()));
            let at = places(&rt);
            let (color, bar) = (at("roles/color"), at("roles/save-bar"));
            assert_eq!(focused(&rt).as_deref(), Some("roles/color"));
            assert!(color[3] <= bar[1] && color[1] <= before[1], "{height} {by}: {color:?} {bar:?}");
            press(&mut rt, Key::Backspace);
            assert!(rt.find("roles/save-bar").is_none());
            assert_eq!(places(&rt)("roles/color"), color, "{height} {by}");
        }
    }

    /// Tab never goes to a field behind the save bar, wherever the page is scrolled to and however
    /// much the bar has to say.
    #[test]
    fn focused_fields_stay_clear_of_the_save_bar() {
        for scene in [crate::roles_long as Scene, crate::roles_long_refused] {
            for by in [0.0, 70.0, 400.0] {
                let mut rt = window(scene, SMALLEST);
                for field in ["roles/name", "roles/color", "roles/name"] {
                    press(&mut rt, Key::Tab);
                    assert_eq!(focused(&rt).as_deref(), Some(field));
                    let at = places(&rt);
                    let (place, bar) = (at(field), at("roles/save-bar"));
                    let shown = place[1] >= crate::ui::TITLEBAR_HEIGHT && place[3] <= bar[1];
                    assert!(shown, "{by}: {field} {place:?} {bar:?}");
                    scroll(&mut rt, by);
                }
            }
        }
    }

    /// Opens a settings tab after scrolling the one that's open by `by`.
    fn leave_for(rt: &mut Runtime<crate::state::State>, by: f32, tab: &str) {
        scroll_at(rt, by);
        rt.click(&format!("server-settings/tab-{tab}"));
        settle(rt);
    }

    fn scroll_at(rt: &mut Runtime<crate::state::State>, by: f32) {
        rt.wheel(600.0, 300.0, -by);
        settle(rt);
    }

    /// Where everything with a key is, and which of it has focus.
    fn layout(rt: &Runtime<crate::state::State>) -> Vec<(String, [f32; 4], bool)> {
        rt.elements().into_iter().filter_map(|e| Some((e.key?, e.rect, e.focused))).collect()
    }

    /// Types in `field`, which has to stay in view, with its caret where Rune takes it to be.
    fn type_in(rt: &mut Runtime<crate::state::State>, field: &str) {
        rt.click(field);
        press(rt, Key::Text("x".into()));
        assert_eq!(focused(rt).as_deref(), Some(field));
        let at = places(rt)(field);
        assert!(at[1] >= crate::ui::TITLEBAR_HEIGHT && at[3] <= SMALLEST.1, "{field} {at:?}");
        let [x, y, w, h] = rt.elements().into_iter().find(|e| e.focused).unwrap().caret.unwrap();
        let inside = x >= at[0] && y >= at[1] && x + w <= at[2] && y + h <= at[3];
        assert!(inside, "{field} {at:?}: caret at {:?}", [x, y, x + w, y + h]);
    }

    /// How far Roles was scrolled means nothing to the page opened after it.
    #[test]
    fn scrolling_roles_leaves_other_pages_alone() {
        for (tab, by, field) in [("Overview", 200.0, "server/motd"), ("Channels", 2000.0, "server/new-name")] {
            let after = |scrolled: f32| {
                let mut rt = window(crate::roles_long, SMALLEST);
                leave_for(&mut rt, scrolled, tab);
                let opened = layout(&rt);
                scroll_at(&mut rt, by);
                type_in(&mut rt, field);
                (opened, layout(&rt))
            };
            assert_eq!(after(600.0), after(0.0), "{tab}");
        }
    }

    /// Nor the other way round.
    #[test]
    fn scrolling_other_pages_leaves_roles_alone() {
        for scene in [crate::channel_settings as Scene, crate::server_overview] {
            let after = |scrolled: f32| {
                let mut rt = window(scene, SMALLEST);
                leave_for(&mut rt, scrolled, "Roles");
                let opened = layout(&rt);
                rt.click(&format!("roles/role-{}", crate::MODERATOR));
                settle(&mut rt);
                type_in(&mut rt, "roles/name");
                assert!(rt.find("roles/save-bar").is_some());
                (opened, layout(&rt))
            };
            assert_eq!(after(300.0), after(0.0));
        }
    }

    /// Losing Manage roles closes the page, and its save bar, on the next one's own terms.
    #[test]
    fn losing_the_page_with_unsaved_changes_leaves_the_next_one_alone() {
        let after = |scrolled: f32| {
            let mut rt = window(crate::roles_long, SMALLEST);
            scroll_at(&mut rt, scrolled);
            assert!(rt.find("roles/save-bar").is_some());
            rt.update(|s, _| {
                let mut roles = crate::demo_roles();
                roles[0].permissions = fireside_proto::Permissions::CHANNEL_MANAGEMENT;
                crate::set_roles(s, roles, &[]);
                crate::lose_server(s);
            });
            settle(&mut rt);
            assert!(rt.find("roles/save-bar").is_none() && rt.find("roles").is_none());
            let moved = layout(&rt);
            leave_for(&mut rt, 0.0, "Channels");
            let top = places(&rt)("settings/page-Channels")[1];
            scroll_at(&mut rt, 2000.0);
            assert!(places(&rt)("settings/page-Channels")[1] < top - 20.0);
            type_in(&mut rt, "server/new-name");
            (moved, layout(&rt))
        };
        assert_eq!(after(600.0), after(0.0));
    }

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
        let text = |scene: Scene, protocol: u32, key: &str| {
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
        for (scene, key) in [(crate::roles as Scene, "roles/perm-add_reactions"), (crate::channel_perms, &row)] {
            let now = text(scene, JOIN_SINCE, key);
            assert!(now.contains("Add new reactions") && now.contains("can still join"), "{key}");
            let older = text(scene, JOIN_SINCE - 1, key);
            assert!(!older.contains("Add new reactions") && older.contains("older version"), "{key}");
        }
    }
}
