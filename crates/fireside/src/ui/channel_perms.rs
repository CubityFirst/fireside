//! The channel permissions dialog: per-role overrides of what can be done in one channel. Roles
//! with an override are listed on the left; the selected one's permissions are on the right, each
//! Deny, Inherit or Allow. Changes apply as they're made.

use fireside_proto::perms::{channel_permissions_for, permission_info};
use fireside_proto::{Channel, ChannelKind, EVERYONE_ROLE, Permissions, Role, RoleColor};
use rune::{Color, El, ScrollSpec, Tx, col, el, icon, row, text};

use super::widgets::{Kind, button, dropdown, segment, segments, separator, switch};
use crate::channel_admin::{OVERRIDE_MENU, OverrideState};
use crate::icons;
use crate::state::{Server, State};
use crate::theme::{self, Palette};

/// What a permission means in a channel, which is narrower than its server-wide description.
fn describe(server: &Server, channel: &Channel, perm: Permissions) -> (&'static str, &'static str) {
    if channel.kind == ChannelKind::Voice {
        match perm {
            p if p == Permissions::VIEW_CHANNELS && server.has_chat(channel) => {
                return ("View channel", "See this channel and who's in the call, and read all of its chat.");
            }
            p if p == Permissions::VIEW_CHANNELS => return ("View channel", "See this channel and who's in the call."),
            p if p == Permissions::SEND_MESSAGES => {
                return ("Send messages", "Write in this channel's chat, in the call or not.");
            }
            _ => {}
        }
    }
    match perm {
        p if p == Permissions::VIEW_CHANNELS => ("View channel", "See this channel and read its messages."),
        p if p == Permissions::SEND_MESSAGES => ("Send messages", "Post in this channel."),
        p if p == Permissions::ADD_REACTIONS => match server.older_reactions_permission() {
            Some(older) => (older.label, older.description),
            None => (
                "Add new reactions",
                "React here with an emoji a message doesn't have yet. Without this, people can still join reactions \
                 already there.",
            ),
        },
        p if p == Permissions::BYPASS_SLOW_MODE => {
            ("Bypass slow mode", "Post here without waiting out the channel's slow mode.")
        }
        p if p == Permissions::CONNECT_VOICE => ("Connect", "Join this voice channel."),
        p if p == Permissions::SPEAK => ("Speak", "Be heard in this voice channel."),
        _ => permission_info(perm).map_or(("", ""), |i| (i.label, i.description)),
    }
}

/// The dialog's body, scrolling once it's `max_h` high.
pub fn body(s: &State, server: &Server, channel: &Channel, max_h: f32, p: &Palette) -> El {
    let selected = server.role(s.channel_dialog.override_role).map_or(EVERYONE_ROLE, |r| r.id);
    let intro = "Change what roles can do here. Inherit follows the role's server-wide permissions. A role's \
        Allow beats Deny on @everyone, and Allow on any of someone's roles beats Deny on another. Administrators \
        can always see and do everything.";
    col()
        .key("perms")
        .w_full()
        .max_h(max_h)
        .scroll(ScrollSpec::default())
        .scroll_edge_fade(12.0)
        .gap(16.0)
        .child(text(intro).font(theme::LABEL).color(p.muted).w_full().wrap())
        .child(private_switch(server, channel, p))
        .child(
            row()
                .w_full()
                .gap(16.0)
                .child(role_list(server, channel, selected, p))
                .child(role_overrides(server, channel, selected, p)),
        )
}

/// "Private channel": Deny View channel on `@everyone`, the usual way to hide one.
fn private_switch(server: &Server, channel: &Channel, p: &Palette) -> El {
    let on = Server::is_private(channel);
    let next = if on { OverrideState::Inherit } else { OverrideState::Deny };
    let refusal = server.override_refusal(channel, EVERYONE_ROLE, Permissions::VIEW_CHANNELS, next);
    let hint = match (on, refusal) {
        (_, Some(why)) => why,
        (true, None) => "Only administrators and roles allowed to view it below can see it.",
        (false, None) => "Hide it from everyone except administrators and the roles you allow below.",
    };
    let id = channel.id;
    let mut r = row()
        .key("perms/private")
        .role("switch")
        .label("Private channel")
        .checked(on)
        .w_full()
        .padding(12.0)
        .gap(14.0)
        .center_y()
        .radius(10.0)
        .fill(p.bg)
        .border(1.0, p.separator)
        .child(icon(&icons::LOCK, 18.0).color(if on { p.text } else { p.faint }))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(2.0)
                .child(text("Private channel").font(theme::TITLE).color(p.text))
                .child(text(hint).font(theme::LABEL).color(p.faint).w_full().wrap()),
        )
        .child(switch(on, p));
    r = if refusal.is_none() {
        r.hover_fill(p.hover)
            .on_press(move |s: &mut State| s.set_override(id, EVERYONE_ROLE, Permissions::VIEW_CHANNELS, next))
    } else {
        r.disabled(true).dim(0.6)
    };
    r
}

/// A role's colour as a dot, or a hollow ring when it has none.
fn dot(color: Option<RoleColor>, p: &Palette) -> El {
    let d = el().size(10.0, 10.0).radius(5.0);
    match color {
        Some(c) => d.fill(Color::srgb(c)),
        None => d.border(1.5, p.faint),
    }
}

/// Tallest the list of roles grows before it scrolls: about eight roles.
const ROLE_LIST_MAX_H: f32 = 8.0 * 34.0;

fn role_list(server: &Server, channel: &Channel, selected: fireside_proto::RoleId, p: &Palette) -> El {
    let mut list = col().key("perms/role-rows").w_full().max_h(ROLE_LIST_MAX_H).gap(2.0).scroll(ScrollSpec::default());
    for role in server.override_roles(channel, selected) {
        let id = role.id;
        let is_selected = id == selected;
        let overridden = channel.overwrite(id).is_some_and(|o| !o.is_empty());
        let mut r = row()
            .key(format!("perms/role-{id}"))
            .role("tab")
            .label(role.name.clone())
            .w_full()
            .h(32.0)
            .px(8.0)
            .gap(8.0)
            .center_y()
            .radius(6.0)
            .fill(if is_selected { p.selected } else { Color::TRANSPARENT })
            .hover_fill(if is_selected { p.selected } else { p.hover })
            .child(dot(role.color, p))
            .child(
                text(role.name.clone())
                    .font(theme::BODY)
                    .color(if is_selected || overridden { p.text } else { p.muted })
                    .single_line()
                    .grow(1.0)
                    .shrink(),
            )
            .on_press(move |s: &mut State| s.select_override_role(id));
        if overridden {
            r = r.child(el().size(6.0, 6.0).radius(3.0).fill(p.accent)).help("Has overrides here");
        }
        list = list.child(r);
    }
    let channel_id = channel.id;
    col()
        .key("perms/roles")
        .w(190.0)
        .self_start()
        .padding(6.0)
        .gap(2.0)
        .radius(10.0)
        .fill(p.sidebar)
        .child(text("ROLES").font(theme::SECTION).color(p.faint).px(8.0).pt(4.0).pb(4.0))
        .child(list)
        .child(separator(p).my(4.0))
        .child(
            dropdown(OVERRIDE_MENU, "Add a role…", p)
                .h(34.0)
                .on_press(move |s: &mut State, tx: &mut Tx| s.override_role_menu(channel_id, tx)),
        )
}

fn role_overrides(server: &Server, channel: &Channel, selected: fireside_proto::RoleId, p: &Palette) -> El {
    let Some(role) = server.role(selected) else { return col() };
    let o = channel.overwrite(role.id);
    let mut header = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(dot(role.color, p))
        .child(text(role.name.clone()).font(theme::TITLE).color(p.text).single_line().grow(1.0).shrink());
    if o.is_some_and(|o| !o.is_empty()) && server.can_override(role.id) {
        let (channel_id, role_id) = (channel.id, role.id);
        header = header.child(
            button("perms/clear", "Clear", Kind::Ghost, p)
                .help("Remove this role's overrides here")
                .on_press(move |s: &mut State| s.clear_override(channel_id, role_id)),
        );
    }
    let mut body = col().key("perms/editor").grow(1.0).shrink().gap(2.0).child(header).child(separator(p).my(6.0));
    if !server.can_override(role.id) {
        body = body.child(
            text("This role is ranked level with or above your highest role, so you can't change it.")
                .font(theme::LABEL)
                .color(p.faint)
                .w_full()
                .wrap()
                .pb(6.0),
        );
    }
    let chat = server.has_chat(channel);
    if channel.kind == ChannelKind::Voice && chat {
        body = body.child(
            text(
                "Everyone who can view this channel can read its chat at any time, including what was said in calls \
                 they weren't in. Connect and Speak are only about the call.",
            )
            .font(theme::LABEL)
            .color(p.muted)
            .w_full()
            .wrap()
            .pb(4.0),
        );
    }
    for &perm in channel_permissions_for(channel.kind) {
        // Without a chat, the rest have nothing to act on in a voice channel.
        let about_call = [Permissions::VIEW_CHANNELS, Permissions::CONNECT_VOICE, Permissions::SPEAK].contains(&perm);
        if !chat && !about_call {
            continue;
        }
        // Nothing to allow or deny on a server from before it.
        if server.unsupported_permissions().has(perm) {
            continue;
        }
        body = body.child(perm_row(server, channel, role, perm, OverrideState::of(o, perm), p));
    }
    if chat && channel.slow_mode_secs == 0 {
        body = body.child(
            text("Slow mode is off here, so Bypass slow mode does nothing until it's turned on.")
                .font(theme::LABEL)
                .color(p.faint)
                .w_full()
                .wrap()
                .pt(4.0),
        );
    }
    body
}

/// One permission: what it means, what the role has server-wide, and Deny / Inherit / Allow.
fn perm_row(
    server: &Server,
    channel: &Channel,
    role: &Role,
    perm: Permissions,
    state: OverrideState,
    p: &Palette,
) -> El {
    let (label, description) = describe(server, channel, perm);
    // `@everyone`'s own bits, or the role's: what Inherit means for it.
    let base = role.permissions.expand().has(perm) || role.permissions.has(Permissions::ADMINISTRATOR);
    let inherit = match (role.is_everyone(), base) {
        (true, true) => "Everyone has it server-wide.",
        (true, false) => "Nobody has it server-wide unless a role gives it.",
        (false, true) => "This role has it server-wide.",
        (false, false) => "This role doesn't give it server-wide.",
    };
    let (channel_id, role_id) = (channel.id, role.id);
    let choices = OverrideState::ALL
        .iter()
        .map(|&choice| {
            let key = format!("perms/{}-{}", perm.0.trailing_zeros(), choice.label().to_lowercase());
            let mut seg = segment(key, choice.label(), choice == state, p);
            if choice == state && choice != OverrideState::Inherit {
                let tint = if choice == OverrideState::Allow { p.live } else { p.danger };
                seg = seg.fill(tint.alpha(0.28)).hover_fill(tint.alpha(0.28));
            }
            match server.override_refusal(channel, role_id, perm, choice) {
                _ if choice == state => seg.disabled(true),
                Some(why) => seg.disabled(true).dim(0.45).help(why),
                None => seg.on_press(move |s: &mut State| s.set_override(channel_id, role_id, perm, choice)),
            }
        })
        .collect();
    row()
        .key(format!("perms/perm-{}", perm.0.trailing_zeros()))
        .w_full()
        .py(8.0)
        .gap(14.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(2.0)
                .child(text(label).font(theme::BODY).color(p.text))
                .child(text(description).font(theme::LABEL).color(p.faint).w_full().wrap())
                .child(text(inherit).font(theme::LABEL).color(p.faint).w_full().wrap()),
        )
        .child(segments(choices, p))
}
