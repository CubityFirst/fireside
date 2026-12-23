//! A server: channel sidebar | chat | member list.

use std::borrow::Cow;
use std::collections::HashMap;
use std::f32::consts::FRAC_PI_2;

use fireside_proto::automod::HeldMessage;
use fireside_proto::perms::hoisted_role;
use fireside_proto::{
    Category, CategoryId, Channel, ChannelId, ChannelKind, MassMention, Member, MessageId, Permissions, Presence,
    RoleId, TextMessage, UserInfo,
};
use rune::{
    Align, Color, DragPayload, El, PayloadHover, PointerPress, ScrollSpec, Side, Tx, col, el, icon, row, spacer, text,
    text_input,
};

use super::rows::{self, List, Row};
use super::widgets::{
    self, Kind, button, icon_button, ping_badge, section, separator, user_picture, user_picture_presence, voice_badges,
};
use super::{
    attachments, automod, channel_links, emoji, emoji_picker, gif_picker, integrations, markdown, names, reply,
    role_icon,
};
use crate::attach::Item;
use crate::channel_admin::{CategoryDrag, ChannelDrag, DialogKind, Dragged, DropSlot};
use crate::compose::{self, Target};
use crate::icons;
use crate::replies::CHAT_SCROLL;
use crate::state::{Pick, Server, ServerTab, State, Status, UserTab, WhoPicker};
use crate::theme::{self, Palette};
use crate::voice_chat;

/// Width of the server rail and the channel sidebar, left of the chat or the call.
pub(super) const BESIDE: f32 = 72.0 + 248.0;

pub fn page(s: &State, window: (f32, f32), p: &Palette) -> El {
    let Some(server) = s.current() else { return el() };
    if let Some(removed) = &server.removed {
        return row().w_full().h_full().child(sidebar(s, server, p)).child(super::bans::removed(server, removed, p));
    }
    if let Some(provider) = &server.sign_in.needed {
        let page = super::sign_in::page(server, provider, p);
        return row().w_full().h_full().child(sidebar(s, server, p)).child(page);
    }
    // The call view takes the chat's place, and the member list's room. It shares with its own chat,
    // or with what was opened from there.
    let beside = s.call_chat_open().then(|| {
        let w = super::voice_chat::pane_width(window.0);
        if s.search_open() {
            (super::search::panel(s, server, p), super::search::WIDTH)
        } else if s.mentions_open() {
            (super::mentions::panel(s, server, p), super::search::WIDTH)
        } else {
            (row().w(w).h_full().child(chat(s, server, (w, window.1), p)), w)
        }
    });
    let call = super::call::view(s, server, window, beside, p);
    let in_call = call.is_some();
    let main = match call {
        Some(call) => call,
        // Nothing to read here: say why rather than showing an empty chat.
        None if server.status == Status::Online && server.text_channel.is_none() => no_channels(server, p),
        None => chat(s, server, (chat_room(s, server, window.0), window.1), p),
    };
    let mut page = row().w_full().h_full().child(sidebar(s, server, p)).child(main);
    if s.search_open() && !in_call {
        // In the member list's place.
        page = page.child(super::search::panel(s, server, p));
    } else if s.mentions_open() && !in_call {
        page = page.child(super::mentions::panel(s, server, p));
    } else if server.status == Status::Online && !in_call && s.settings.show_members {
        page = page.child(members(s, server, p));
    }
    page
}

/// Whether `u` is talking right now (others from voice packets, yourself from the mic).
fn speaking(s: &State, server: &Server, u: &UserInfo) -> bool {
    if server.session == Some(u.session) { s.local_speaking } else { server.speaking.contains(&u.session) }
}

fn on_user_menu(session: u32) -> impl Fn(&mut State, PointerPress, &mut Tx) + 'static {
    move |s: &mut State, at, tx| s.user_menu(session, at, tx)
}

/// How long after someone's last message a new one from them still stacks under it.
const GROUP_WINDOW_SECS: i64 = 7 * 60;

/// Whether `m` stacks under `before`, the message just above it: same author, sent soon after.
/// A reply never does: it starts a group of its own, under the line to what it answers.
fn continues_group(before: &TextMessage, m: &TextMessage) -> bool {
    m.reply.is_none()
        && before.author_uid == m.author_uid
        && (0..GROUP_WINDOW_SECS).contains(&(m.sent_at - before.sent_at))
}

/// Opens a message author's card beside `anchor`: their live one while `session` is connected,
/// otherwise what the server remembers about them.
fn on_author(session: Option<u32>, m: &TextMessage, anchor: String) -> impl Fn(&mut State, &mut Tx) + 'static {
    let (uid, nickname) = (m.author_uid.clone(), m.author_nickname.clone());
    move |s: &mut State, tx: &mut Tx| {
        tx.instant();
        match session {
            Some(session) => s.open_profile_card(Some(session), anchor.clone(), Side::Right),
            None => s.open_offline_card(uid.clone(), nickname.clone(), anchor.clone(), Side::Right),
        }
    }
}

/// Opens `session`'s profile card beside the element keyed `anchor`.
fn on_profile(session: u32, anchor: String, side: Side) -> impl Fn(&mut State, &mut Tx) + 'static {
    move |s: &mut State, tx: &mut Tx| {
        tx.instant();
        s.open_profile_card(Some(session), anchor.clone(), side)
    }
}

// ---------------------------------------------------------------------------------------------
// Sidebar

fn sidebar(s: &State, server: &Server, p: &Palette) -> El {
    let header = row()
        .key("sidebar/header")
        .h(48.0)
        .w_full()
        .pl(16.0)
        .pr(8.0)
        .center_y()
        .child(text(server.bookmark.name.clone()).font(theme::TITLE).color(p.text).single_line().grow(1.0).shrink())
        .child(icon_button("sidebar/settings", &icons::GEAR, "Server settings", p.muted, p).on_press(
            |s: &mut State, tx: &mut Tx| {
                tx.instant();
                let tab = s.current().map_or(ServerTab::Local, |sv| sv.default_settings_tab());
                s.open_server_settings(tab)
            },
        ));

    let mut list = col().key("channels").w_full().py(6.0).px(8.0).gap(1.0);
    if server.status == Status::Online {
        list = channel_list(s, list, server, p);
    } else {
        // Turned away for want of it, and not out of reach since.
        let signs_in = server.sign_in.needed.is_some() && server.retry.given_up();
        let msg = match &server.status {
            Status::Connecting if server.retry.retrying() => "Reconnecting…".to_owned(),
            Status::Connecting => "Connecting…".to_owned(),
            Status::Failed(reason) if server.removed.is_some() => reason.clone(),
            Status::Failed(_) if signs_in => "Sign in to see what's here.".to_owned(),
            Status::Failed(reason) => format!("Couldn't connect: {reason}"),
            _ => "Offline".to_owned(),
        };
        list = list.child(text(msg).font(theme::BODY).color(p.muted).w_full().wrap().padding(8.0));
        if !matches!(server.status, Status::Connecting)
            && let Some(secs) = server.retry.seconds_left(crate::slow_mode::now_ms())
        {
            let when = if secs == 0 { "Trying again now…".to_owned() } else { format!("Trying again in {secs}s.") };
            list = list.child(text(when).font(theme::LABEL).color(p.faint).w_full().wrap().px(8.0).pb(8.0));
        }
        // Then the page beside this has the button.
        if !matches!(server.status, Status::Connecting) && server.removed.is_none() && !signs_in {
            list = list.child(
                button("sidebar/reconnect", "Reconnect", Kind::Secondary, p)
                    .mx(8.0)
                    .on_press(|s: &mut State| s.reconnect_current()),
            );
        }
    }
    col()
        .key("sidebar")
        .w(248.0)
        .h_full()
        .fill(p.sidebar)
        .child(header)
        .child(separator(p))
        .child(
            col()
                .key("channels/scroll")
                .w_full()
                .grow(1.0)
                .shrink()
                .scroll(ScrollSpec::default())
                .child(list)
                .on_secondary_press(|s: &mut State, at, tx: &mut Tx| s.sidebar_menu(at, tx)),
        )
        .child(user_panel(s, p))
}

/// `unread`: new messages since you last looked, shown in bold white. `pings`: unread mentions
/// of you there, shown as a badge. `private`: hidden from `@everyone`. `muted`: no message there
/// alerts you.
#[allow(clippy::too_many_arguments)]
fn channel_row(
    key: String,
    glyph: &'static rune::Icon,
    name: &str,
    active: bool,
    selected: bool,
    private: bool,
    muted: bool,
    unread: bool,
    pings: u32,
    p: &Palette,
) -> El {
    let unread = unread || pings > 0;
    let mut r = row()
        .key(key)
        .role("button")
        .w_full()
        .h(32.0)
        .px(8.0)
        .gap(8.0)
        .center_y()
        .radius(6.0)
        .fill(if selected { p.selected } else { Color::TRANSPARENT })
        .hover_fill(if selected { p.selected } else { p.hover })
        .child(icon(glyph, 18.0).color(if active { p.live } else { p.faint }))
        .child(
            text(name.to_owned())
                .font(if unread { theme::BODY_STRONG } else { theme::BODY })
                .color(if selected || active || unread { p.text } else { p.muted })
                .single_line()
                .truncate_fade()
                .grow(1.0)
                .shrink(),
        );
    if private {
        r = r.child(icon(&icons::LOCK, 13.0).color(p.faint));
    }
    if muted {
        r = r.child(icon(&icons::BELL_OFF, 13.0).color(p.faint));
    }
    if pings > 0 {
        r = r.child(ping_badge(pings, p));
    }
    r
}

fn channel_list(s: &State, mut list: El, server: &Server, p: &Palette) -> El {
    let arrange = server.can(Permissions::ARRANGE_CHANNELS);
    let create = server.can(Permissions::CREATE_CHANNELS);
    let dragged_channel = match s.dragging {
        Some(Dragged::Channel(id)) => Some(id),
        _ => None,
    };
    let dragged_category = match s.dragging {
        Some(Dragged::Category(id)) => Some(id),
        _ => None,
    };
    // Categories in order without the one being dragged: what `DropSlot::Category` indexes.
    let category_order: Vec<CategoryId> =
        server.sorted_categories().iter().map(|c| c.id).filter(|id| Some(*id) != dragged_category).collect();
    let category_line = |index: usize| s.drop_slot == Some(DropSlot::Category { index });

    for section in server.sections() {
        let category = section.category.map(|c| c.id);
        let collapsed = category.is_some_and(|id| server.collapsed.contains(&id));
        let mut block = col().key(format!("section-{}", category.map_or("top".into(), |id| id.to_string()))).w_full();
        if let Some(index) = category.and_then(|id| category_order.iter().position(|c| *c == id))
            && category_line(index)
        {
            block = block.child(drop_line(p));
        }
        // Channels in order without the dragged one: what `DropSlot::Channel` indexes.
        let others = section.channels.iter().filter(|c| Some(c.id) != dragged_channel).count();
        let channel_line = |index: usize| s.drop_slot == Some(DropSlot::Channel { category, index });
        if let Some(c) = section.category {
            // Dropping on the header of an empty (or folded) category puts the channel in it.
            let into = channel_line(0) && (others == 0 || collapsed);
            block = block.child(category_header(c, collapsed, arrange, create, into, p));
        }

        let mut index = 0;
        for c in &section.channels {
            let is_dragged = Some(c.id) == dragged_channel;
            let shown = !collapsed || server.text_channel == Some(c.id) || server.my_voice_channel() == Some(c.id);
            // One with something new shows even in a folded category.
            let shown = shown || server.reads.is_unread(c.id) || server.to_review(c.id) > 0;
            if shown {
                if !is_dragged && channel_line(index) {
                    block = block.child(drop_line(p));
                }
                let mut item = channel_item(s, server, c, arrange, p);
                if is_dragged {
                    item = item.dim(0.4);
                }
                block = block.child(item);
            }
            if !is_dragged {
                index += 1;
            }
        }
        if others > 0 && channel_line(others) && !collapsed {
            block = block.child(drop_line(p));
        }
        // Somewhere to drop into the uncategorized spot when it's empty.
        if category.is_none() && others == 0 && dragged_channel.is_some() {
            let mut zone = el().key("drop-top").w_full().h(14.0).radius(4.0);
            if channel_line(0) {
                zone = zone.child(drop_line(p));
            }
            block = block.child(
                zone.accepts_payload(|_: &State, d: &DragPayload| d.is::<ChannelDrag>())
                    .on_payload_hover(|s: &mut State, h: &PayloadHover, _: &mut Tx| s.hover_category(None, h, true))
                    .on_payload_drop(|s: &mut State, _: &DragPayload, _, _: &mut Tx| s.drop_dragged()),
            );
        }
        if arrange && let Some(id) = category {
            block = block
                .accepts_payload(|_: &State, d: &DragPayload| d.is::<CategoryDrag>())
                .on_payload_hover(move |s: &mut State, h: &PayloadHover, _: &mut Tx| {
                    s.hover_category(Some(id), h, false)
                })
                .on_payload_drop(|s: &mut State, _: &DragPayload, _, _: &mut Tx| s.drop_dragged());
            if dragged_category == Some(id) {
                block = block.dim(0.4);
            }
        }
        list = list.child(block);
    }
    if category_line(category_order.len()) && !category_order.is_empty() {
        list = list.child(drop_line(p));
    }
    list
}

/// Where a dragged channel or category would land.
fn drop_line(p: &Palette) -> El {
    el().w_full().h(2.0).my(1.0).radius(1.0).fill(p.accent)
}

/// A category's header: fold it, right-click for options, drag it (`arrange`), add a channel
/// to it (`create`).
fn category_header(c: &Category, collapsed: bool, arrange: bool, create: bool, highlight: bool, p: &Palette) -> El {
    let id = c.id;
    let mut header = row()
        .key(format!("category-{id}"))
        .role("button")
        .label(format!("{} category", c.name))
        .w_full()
        .h(28.0)
        .mt(10.0)
        .pl(2.0)
        .gap(2.0)
        .center_y()
        .radius(4.0)
        .child(icon(&icons::CHEVRON_DOWN, 14.0).color(p.faint).rotate(if collapsed { -FRAC_PI_2 } else { 0.0 }))
        .child(text(c.name.to_uppercase()).font(theme::SECTION).color(p.faint).single_line().grow(1.0).shrink())
        .on_press(move |s: &mut State| s.toggle_category(id))
        .on_secondary_press(move |s: &mut State, at, tx: &mut Tx| s.category_menu(id, at, tx));
    if create {
        header = header.child(
            icon_button(&format!("category-{id}/new"), &icons::PLUS, "Create channel", p.faint, p)
                .size(22.0, 22.0)
                .on_press(move |s: &mut State| s.open_channel_dialog(DialogKind::NewChannel(Some(id)))),
        );
    }
    if arrange {
        header = header
            .drag_payload(CategoryDrag(id))
            .on_payload_drag_start(move |s: &mut State, _: &DragPayload, _: &mut Tx| {
                s.drag_started(Dragged::Category(id))
            })
            .on_payload_drag_end(|s: &mut State, _, _: &mut Tx| s.drag_ended())
            .accepts_payload(|_: &State, d: &DragPayload| d.is::<ChannelDrag>())
            .on_payload_hover(move |s: &mut State, h: &PayloadHover, _: &mut Tx| s.hover_category(Some(id), h, false))
            .on_payload_drop(|s: &mut State, _: &DragPayload, _, _: &mut Tx| s.drop_dragged());
        if highlight {
            header = header.fill(p.selected);
        }
    }
    header
}

/// A channel row, plus who's in it for voice channels. Right-click for options; drag it with
/// `arrange`.
fn channel_item(s: &State, server: &Server, c: &Channel, arrange: bool, p: &Palette) -> El {
    let id = c.id;
    let private = Server::is_private(c);
    let mut row_el = match c.kind {
        ChannelKind::Text => {
            let pings = server.reads.mentions(id);
            let unread = server.reads.is_unread(id);
            let label = match pings {
                0 if unread => format!("{} text channel, unread", c.name),
                0 => format!("{} text channel", c.name),
                1 => format!("{} text channel, 1 unread mention", c.name),
                n => format!("{} text channel, {n} unread mentions", c.name),
            };
            let muted = super::notifications::muted(s, server, id);
            let label = if muted { format!("{label}, muted") } else { label };
            channel_row(
                format!("channel-{id}"),
                &icons::HASH,
                &c.name,
                false,
                server.text_channel == Some(id),
                private,
                muted,
                unread,
                pings,
                p,
            )
            .label(label)
            .children(automod::badge(server, c, p))
            .on_press(move |s: &mut State| s.select_text_channel(id))
        }
        ChannelKind::Voice => {
            let here = server.my_voice_channel() == Some(id);
            let action = match (here, server.can_in(id, Permissions::CONNECT_VOICE)) {
                (true, _) => "Press to open the call",
                (false, true) => "Press to join",
                (false, false) => "You don't have permission to join",
            };
            let open = server.text_channel == Some(id);
            // Its chat, that is: the call sounds the same.
            let muted = server.has_chat(c) && super::notifications::muted(s, server, id);
            let label = format!("{} voice channel{}", c.name, if muted { ", chat muted" } else { "" });
            channel_row(format!("channel-{id}"), &icons::SPEAKER, &c.name, here, open, private, muted, false, 0, p)
                .label(label)
                .help(format!("{} kbps. {action}", c.voice.bitrate / 1000))
                .on_press(move |s: &mut State| s.toggle_voice(id))
                .children(automod::badge(server, c, p))
                .children(super::voice_chat::row_button(server, c, p))
        }
    };
    row_el = row_el.on_secondary_press(move |s: &mut State, at, tx: &mut Tx| s.channel_menu(id, at, tx));
    if arrange {
        row_el = row_el
            .drag_payload(ChannelDrag(id))
            .on_payload_drag_start(move |s: &mut State, _: &DragPayload, _: &mut Tx| {
                s.drag_started(Dragged::Channel(id))
            })
            .on_payload_drag_end(|s: &mut State, _, _: &mut Tx| s.drag_ended());
    }
    let mut item = col().key(format!("channel-item-{id}")).w_full().gap(1.0).child(row_el);
    if c.kind == ChannelKind::Voice {
        // The server keeps each person in voice from one device at a time, so nobody shows twice.
        for u in server.users.iter().filter(|u| u.voice_channel == Some(id)) {
            let elsewhere = server.is_me(u) && server.session != Some(u.session);
            let mut r = row()
                .key(format!("voice-user-{}", u.session))
                .w_full()
                .h(30.0)
                .pl(32.0)
                .pr(8.0)
                .gap(8.0)
                .center_y()
                .radius(6.0)
                .hover_fill(p.hover)
                .child(user_picture_presence(s, u, 22.0, speaking(s, server, u), p.sidebar, p))
                .child(
                    names::colored(text(u.nickname.clone()).font(theme::LABEL), server.name_color(&u.roles), p.muted)
                        .single_line()
                        .grow(1.0)
                        .shrink(),
                );
            r = super::call::voice_user(s, server, u.session, r, p);
            r = super::live::voice_user(s, server, u.session, r, p);
            if let Some(badges) = voice_badges(u.voice, server.may_speak(u), p) {
                r = r.child(badges);
            }
            if elsewhere {
                r = r.help("You, in voice on another device. Join here to move the call to this one.");
            }
            let anchor = format!("voice-user-{}", u.session);
            item = item.child(
                r.role("button")
                    .on_press(on_profile(u.session, anchor, Side::Right))
                    .on_secondary_press(on_user_menu(u.session)),
            );
        }
    }
    if arrange {
        item = item
            .accepts_payload(|_: &State, d: &DragPayload| d.is::<ChannelDrag>())
            .on_payload_hover(move |s: &mut State, h: &PayloadHover, _: &mut Tx| s.hover_channel(id, h))
            .on_payload_drop(|s: &mut State, _: &DragPayload, _, _: &mut Tx| s.drop_dragged());
    }
    item
}

/// Bottom of the sidebar: voice connection, then you, with mute, deafen and settings.
pub(super) fn user_panel(s: &State, p: &Palette) -> El {
    let mut panel = col().key("me").w_full().px(8.0).py(8.0).gap(6.0).fill(p.chrome);
    if let Some(server) = s.voice_server()
        && let Some(channel) = server.my_voice_channel().and_then(|id| server.channel(id))
    {
        panel = panel
            .child(
                row()
                    .w_full()
                    .px(6.0)
                    .gap(8.0)
                    .center_y()
                    .child(
                        col().grow(1.0).shrink().child(text("Voice connected").font(theme::LABEL).color(p.live)).child(
                            text(format!("{} / {}", channel.name, server.bookmark.name))
                                .font(theme::LABEL)
                                .color(p.faint)
                                .truncate_fade(),
                        ),
                    )
                    .children(super::soundboard::voice_button(s, p))
                    .child(icon_button("me/call-stats", &icons::INFO, "Call stats", p.muted, p).on_press(
                        |s: &mut State, tx: &mut Tx| {
                            tx.instant();
                            s.open_call_stats()
                        },
                    ))
                    .child(
                        icon_button("me/leave-voice", &icons::HANG_UP, "Disconnect from voice", p.danger, p)
                            .on_press(|s: &mut State| s.leave_voice()),
                    ),
            )
            .children(super::voice_messages::still_muted_row(s, p))
            .children(super::timeouts::call_note(s, p).or_else(|| super::call::video_buttons(s, p)))
            .children(super::screen_share::sharing_row(s, p))
            .children(super::call::cameras_row(s, p))
            .child(separator(p));
    }
    let muted = s.settings.self_mute || s.settings.self_deaf;
    let deaf = s.settings.self_deaf;
    // Server-applied state on whichever server you're in voice on.
    let enforced = s.voice_server().and_then(|sv| sv.me()).map(|u| u.voice).unwrap_or_default();
    // No `SPEAK` in your voice channel: the microphone stays off, as if server-muted.
    let timed_out = s.call_timeout().is_some();
    let speechless = s.voice_server().and_then(|sv| sv.me().map(|u| !sv.may_speak(u))).unwrap_or(false);
    let mic_color = if enforced.server_mute || speechless || muted { p.danger } else { p.muted };
    let deaf_color = if enforced.server_deaf || deaf { p.danger } else { p.muted };
    // Your status as the server on screen has it; nothing while you're connected nowhere.
    let me_info = s.my_info();
    let presence = me_info.map(|u| (u.shown_presence(), widgets::presence_words(u)));
    let picture = widgets::picture(s, s.me.avatar, &s.me.nickname, &s.me.uid, 32.0, s.local_speaking, p);
    // Your status while you're connected (your card has the level), otherwise your level.
    let subtitle = match presence {
        Some((_, words)) => words.to_owned(),
        None => format!("Level {}", s.me.security_level),
    };
    let me = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            row()
                .key("me/profile")
                .role("button")
                .label("Your profile and status")
                .help("Your profile and status. Right-click to change your status.")
                .grow(1.0)
                .shrink()
                .gap(8.0)
                .px(4.0)
                .py(4.0)
                .radius(8.0)
                .center_y()
                .hover_fill(p.hover)
                .child(widgets::with_presence(picture, 32.0, presence, p.chrome, p))
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .child(text(s.me.nickname.clone()).font(theme::LABEL).color(p.text).single_line())
                        .child(text(subtitle).font(theme::SECTION).color(p.faint).single_line().truncate_fade()),
                )
                .on_press(|s: &mut State, tx: &mut Tx| {
                    tx.instant();
                    s.open_my_card("me/profile".into())
                })
                .on_secondary_press(|s: &mut State, at, tx: &mut Tx| s.presence_menu(at, tx)),
        )
        .child(
            icon_button(
                "me/mute",
                if muted || enforced.server_mute || speechless { &icons::MIC_OFF } else { &icons::MIC },
                if timed_out {
                    "Muted while you're timed out"
                } else if enforced.server_mute {
                    "Muted by the server"
                } else if speechless {
                    "You can't speak in this voice channel"
                } else if muted {
                    "Unmute"
                } else {
                    "Mute"
                },
                mic_color,
                p,
            )
            .on_press(|s: &mut State| s.toggle_mute()),
        )
        .child(
            icon_button(
                "me/deafen",
                if deaf || enforced.server_deaf { &icons::HEADSET_OFF } else { &icons::HEADSET },
                if enforced.server_deaf {
                    "Deafened by the server"
                } else if deaf {
                    "Undeafen"
                } else {
                    "Deafen"
                },
                deaf_color,
                p,
            )
            .on_press(|s: &mut State| s.toggle_deafen()),
        )
        .child(icon_button("me/settings", &icons::GEAR, "User settings", p.muted, p).on_press(
            |s: &mut State, tx: &mut Tx| {
                tx.instant();
                s.open_user_settings(UserTab::Profile)
            },
        ));
    panel.child(me)
}

// ---------------------------------------------------------------------------------------------
// Chat

/// Where the chat goes when you can't see a single text channel here.
fn no_channels(server: &Server, p: &Palette) -> El {
    let (title, body) = if server.channels.is_empty() {
        (
            "No channels to show",
            "You can't see any channels in this server at the moment. Someone who manages the server can \
             give you a role that shows you some.",
        )
    } else {
        (
            "No text channels to show",
            "You can't see any text channels in this server at the moment. The voice channels are in the list on \
             the left.",
        )
    };
    let card = col()
        .key("chat/empty")
        .role("status")
        .label(title)
        .w(380.0)
        .gap(10.0)
        .child(
            el().size(64.0, 64.0).radius(32.0).fill(p.surface).center().child(icon(&icons::LOCK, 28.0).color(p.faint)),
        )
        .child(text(title).font(theme::HEADING).color(p.text).pt(6.0))
        .child(text(body).font(theme::BODY).color(p.muted).w_full().wrap());
    // Shown here too, as chat() would: say, why a voice channel couldn't be joined.
    let card = match &server.notice {
        Some(notice) => card.child(text(notice.clone()).font(theme::LABEL).color(p.warn).w_full().wrap()),
        None => card,
    };
    col().key("chat").grow(1.0).shrink().h_full().fill(p.bg).center().child(card)
}

/// What gets a mention chip in message `m`: `people` (whoever's online), and the `@everyone` and
/// roles it really pinged.
pub(super) fn chips<'a>(server: &'a Server, people: &'a [&'a str], m: &TextMessage) -> markdown::Chips<'a> {
    markdown::Chips {
        people,
        mass: m.mass.is_some(),
        roles: m
            .role_pings
            .iter()
            .filter_map(|id| server.role(*id))
            .map(|r| (r.name.as_str(), r.color.map(Color::srgb)))
            .collect(),
    }
}

/// With less room than this the chat's header leaves out the topic and packs its buttons.
const TIGHT_HEADER: f32 = 480.0;
/// With less than this, beside a panel in the smallest window, the bell goes too: the channel's
/// menu has the same. Beside a call it stays, as the title there is short.
const BELL_ROOM: f32 = 350.0;

/// How wide the chat is in a window `window` wide.
fn chat_room(s: &State, server: &Server, window: f32) -> f32 {
    let beside = if s.search_open() || s.mentions_open() {
        super::search::WIDTH
    } else if server.status == Status::Online && s.settings.show_members {
        MEMBERS_WIDTH
    } else {
        0.0
    };
    window - BESIDE - beside
}

/// Who wrote message `m`, for above it: their picture, and their name with when they sent it.
/// `author` is them, if they're online: that shows their live avatar.
pub(super) fn author(s: &State, server: &Server, m: &TextMessage, author: Option<&UserInfo>, p: &Palette) -> (El, El) {
    let mut pic = match author {
        Some(u) => user_picture(s, u, 38.0, false, p),
        None => integrations::author_picture(s, server, &m.author_uid, &m.author_nickname, 38.0, p),
    };
    let name = text(author.map_or(m.author_nickname.clone(), |u| u.nickname.clone())).font(theme::TITLE);
    let mut name = names::colored(name, author.and_then(|u| server.name_color(&u.roles)), p.text)
        .single_line()
        .truncate_fade()
        .shrink();
    // Authors open their card; offline ones show what the server remembers.
    let session = author.map(|u| u.session);
    let (pic_key, name_key) = (format!("msg-{}/avatar", m.id), format!("msg-{}/author", m.id));
    let badge = integrations::badge(&m.author_uid, p);
    if badge.is_none() {
        pic = pic.key(pic_key.clone()).role("button").on_press(on_author(session, m, pic_key));
        name = name.key(name_key.clone()).role("button").on_press(on_author(session, m, name_key));
    } else {
        // Webhooks and apps have no card. The badge stays in sight past a long name.
        name = name.truncate_fade().shrink();
    }
    let sent = text(super::timestamp::header(m.sent_at))
        .font(theme::LABEL)
        .color(p.faint)
        .single_line()
        .help(super::timestamp::full(m.sent_at));
    // Goes by what they hold now, like the name's colour: neither shows for someone offline.
    let icon = author
        .and_then(|u| role_icon::of(s, server, &u.roles, role_icon::CHAT_SIZE, format!("msg-{}/role-icon", m.id)));
    let name = role_icon::after(name, icon);
    (pic, row().w_full().gap(8.0).center_y().child(name).children(badge).child(sent))
}

/// A row among a channel's messages.
#[derive(Clone, Copy)]
enum ChatRow<'a> {
    /// Above the first new message.
    NewLine,
    /// And whether it carries on the run of the one before it.
    Message(&'a TextMessage, bool),
    /// Waiting for a moderator.
    Held(&'a HeldMessage),
}

/// The open channel's messages and message box: in the main area, or beside the call they belong
/// to. `room` is how wide that is, and how high the window is.
fn chat(s: &State, server: &Server, (room, window_h): (f32, f32), p: &Palette) -> El {
    let beside_call = s.call_chat_open();
    let channel = server.text_channel.and_then(|id| server.channel(id));
    // The channel's topic, or the server's message of the day when it has none.
    let motd = match channel.map(|c| c.topic.clone()).filter(|t| !t.is_empty()) {
        Some(topic) => topic,
        None => server.info.as_ref().map(|i| i.motd.clone()).unwrap_or_default(),
    };

    let voice = channel.filter(|c| c.kind == ChannelKind::Voice);
    let tight = room < TIGHT_HEADER;
    let mut header = row().key("chat/header").h(48.0).w_full().px(16.0).gap(10.0).center_y();
    if let Some(c) = channel {
        // Beside the call its name is above both already.
        let (glyph, title) = match voice {
            Some(_) if beside_call => (&icons::CHAT, "Chat"),
            Some(c) => (&icons::SPEAKER, c.name.as_str()),
            None => (&icons::HASH, c.name.as_str()),
        };
        let badge = super::slow_mode::header_badge(c, p);
        header = header.child(icon(glyph, 20.0).color(p.faint));
        // In the narrowest pane, "Chat" doesn't fit next to the badge and the buttons.
        if !(beside_call && badge.is_some() && room < BELL_ROOM) {
            let title = text(title.to_owned()).font(theme::TITLE).color(p.text);
            header = header.child(title.single_line().truncate_fade().shrink());
        }
        if let Some(badge) = badge {
            header = header.child(badge);
        }
    }
    if !motd.is_empty() && !tight && voice.is_none() {
        header = header
            .child(el().w(1.0).h(20.0).fill(p.separator))
            .child(text(motd).font(theme::LABEL).color(p.faint).single_line().truncate_fade().grow(1.0).shrink());
    } else {
        header = header.child(spacer());
    }
    let bell = channel.filter(|_| beside_call || room >= BELL_ROOM);
    let mut buttons = row()
        .gap(if tight { 2.0 } else { 10.0 })
        .center_y()
        .children(voice.filter(|_| !beside_call).and_then(|c| super::voice_chat::join_button(server, c, p)))
        .children(bell.map(|c| super::notifications::bell(s, server, c.id, p)))
        .children(super::search::button(s, server, p))
        .children(super::mentions::button(s, server, p))
        .children(super::pins::button(s, server, p));
    // Shows or hides the member list (only there while online), remembered across restarts.
    if beside_call {
        buttons = buttons.child(icon_button("chat/close", &icons::CLOSE, "Close the chat", p.muted, p).on_press(
            |s: &mut State, tx: &mut Tx| {
                tx.instant();
                s.close_call_chat()
            },
        ));
    } else if server.status == Status::Online {
        // Search and mentions take the list's place while they're open.
        let shown = s.settings.show_members && !s.search_open() && !s.mentions_open();
        let help = if shown { "Hide member list" } else { "Show member list" };
        buttons = buttons.child(
            icon_button("chat/members-toggle", &icons::PEOPLE, help, if shown { p.text } else { p.muted }, p).on_press(
                |s: &mut State, tx: &mut Tx| {
                    tx.instant();
                    let covered = s.search_open() || s.mentions_open();
                    s.close_search();
                    s.close_mentions();
                    if !covered || !s.settings.show_members {
                        s.toggle_members()
                    }
                },
            ),
        );
    }

    header = header.child(buttons);

    // No bottom padding: the typing indicator's row sits under the last message.
    let mut messages = col().w_full().gap(12.0).px(8.0).pt(12.0).children(super::search::show_older(s, p));
    // Everyone a mention could name: whoever's online, you included.
    let nicknames: Vec<&str> = server.users.iter().map(|u| u.nickname.as_str()).collect();
    // The first device of each person online, to look authors up in. Backwards, so the first stays.
    let authors: HashMap<&str, &UserInfo> = server.users.iter().rev().map(|u| (u.uid.as_str(), u)).collect();
    let online = server.status == Status::Online && channel.is_some();
    let may_send = channel.is_some_and(|c| server.can_in(c.id, Permissions::SEND_MESSAGES));
    let now = crate::slow_mode::now_ms();
    let waiting = channel.map(|c| s.held_shown(server, c.id)).unwrap_or_default();
    match channel.and_then(|c| server.messages.get(&c.id)) {
        Some(list) if !list.is_empty() || !waiting.is_empty() => {
            // The picker reacting to a message keeps its controls up while the pointer is in it.
            let reacting_to = s.reacting_to();
            let line_above = super::mentions::line_above(s, list);
            // A card opened from a message stays beside it.
            let card = s.profile_card.as_ref().and_then(|c| crate::replies::row_message(&c.anchor));
            // Runs of messages from one author stack under a single avatar and name, with wider
            // spacing between the runs. Messages waiting for a moderator go where they would be, and
            // end a run. The line above the first new message is a row too.
            let mut shown: Vec<ChatRow> = Vec::with_capacity(list.len() + waiting.len() + 1);
            let mut rows = Vec::with_capacity(list.len() + waiting.len() + 1);
            let gap = |rows: &[Row]| if rows.is_empty() { 0.0 } else { 12.0 };
            // It and the message it becomes are never both there, so they can have the same id.
            let held_row = |h: &HeldMessage, rows: &[Row]| Row {
                id: h.message.id as u128,
                gap: gap(rows),
                height: None,
                look: rows::look(("held", server.moderates(h.message.channel), server.timed_out(), h.words.len())),
                keep: card == Some(h.message.id),
            };
            let mut waiting = waiting.into_iter().peekable();
            for (i, m) in list.iter().enumerate() {
                while let Some(h) = waiting.next_if(|h| h.message.id < m.id) {
                    rows.push(held_row(h, &rows));
                    shown.push(ChatRow::Held(h));
                }
                let new = line_above == Some(m.id);
                let after_held = matches!(shown.last(), Some(ChatRow::Held(_)));
                let continues = !new && !after_held && i > 0 && continues_group(&list[i - 1], m);
                if new {
                    rows.push(Row { id: u128::MAX, gap: gap(&rows), height: None, look: 0, keep: false });
                    shown.push(ChatRow::NewLine);
                }
                let edits = s.is_editing(m.channel, m.id);
                let reactions = m.reactions.iter().map(|r| (&r.emoji, r.count)).collect::<Vec<_>>();
                let look = (continues, edits, m.edited_at, m.body.len(), m.attachments.len(), reactions);
                rows.push(Row {
                    id: m.id as u128,
                    gap: if continues { 2.0 } else { gap(&rows) },
                    height: None,
                    look: rows::look(look),
                    keep: edits || [s.hovered_message, reacting_to, card].contains(&Some(m.id)),
                });
                shown.push(ChatRow::Message(m, continues));
            }
            for h in waiting {
                rows.push(held_row(h, &rows));
                shown.push(ChatRow::Held(h));
            }
            let list = List {
                name: CHAT_SCROLL,
                of: rows::look((server.bookmark.id, server.text_channel)),
                width: room,
                below: 0.0,
                from_bottom: true,
            };
            // Links, spoilers, files and what to do about a held one.
            let stop = |i: usize| match shown[i] {
                ChatRow::NewLine => false,
                ChatRow::Held(_) => true,
                ChatRow::Message(m, _) => {
                    !m.attachments.is_empty() || ["://", "||", "#!"].iter().any(|link| m.body.contains(link))
                }
            };
            let key = |i: usize| match shown[i] {
                ChatRow::NewLine => String::new(),
                ChatRow::Held(h) => automod::row_key(h.message.id),
                ChatRow::Message(m, _) => crate::replies::row_key(m.id),
            };
            let message = |i: usize| {
                let (m, continues) = match shown[i] {
                    ChatRow::NewLine => return super::mentions::line(p),
                    ChatRow::Held(h) => {
                        let author = authors.get(h.message.author_uid.as_str()).copied();
                        return automod::held(s, server, h, author, &nicknames, p);
                    }
                    ChatRow::Message(m, continues) => (m, continues),
                };
                let (pic, mut content) = if continues {
                    // Line the text up under the first message's, past the avatar's column; the
                    // time of day shows there while the pointer is on the message.
                    let mut gutter = el().w(38.0).h(20.0).center();
                    if s.hovered_message == Some(m.id) {
                        gutter = gutter.child(
                            text(super::timestamp::clock(m.sent_at))
                                .font(theme::MONO)
                                .color(p.faint)
                                .single_line()
                                .help(super::timestamp::full(m.sent_at)),
                        );
                    }
                    (gutter, col().grow(1.0).shrink().gap(3.0))
                } else {
                    let (pic, heading) = author(s, server, m, authors.get(m.author_uid.as_str()).copied(), p);
                    (pic, col().grow(1.0).shrink().gap(3.0).child(heading))
                };
                // Markdown, or big emoji when that's all the message is.
                let custom = super::custom_emoji::of(s, server.bookmark.id);
                let is_custom = |id| super::custom_emoji::by_id(custom, id).is_some();
                // An older server sends its emoji as `:name:`: tag them as a newer one would.
                let text = if server.supports(fireside_proto::emoji::TOKENS_SINCE) {
                    Cow::Borrowed(m.body.as_str())
                } else {
                    Cow::Owned(fireside_proto::emoji::tag(&m.body, custom))
                };
                let chips = chips(server, &nicknames, m);
                let (channel, id) = (m.channel, m.id);
                let edited = m.edited_at.is_some();
                let active = s.hovered_message == Some(id) || reacting_to == Some(id);
                if s.is_editing(channel, id) {
                    content = content.child(edit_box(s, p));
                } else {
                    let body = match emoji::emoji_only_count(&text, is_custom) {
                        Some(1..=3) if edited => {
                            col().child(markdown::jumbo(s, server.bookmark.id, &text)).child(markdown::edited_mark(p))
                        }
                        Some(1..=3) => markdown::jumbo(s, server.bookmark.id, &text),
                        _ => markdown::message(s, (server.bookmark.id, m.id), &text, &chips, edited, p),
                    };
                    let image_only = super::embeds::image_only(s, &m.body);
                    // Files alone need no text over them.
                    let files_only = m.body.is_empty() && !m.attachments.is_empty();
                    if !image_only && !files_only {
                        content = content.child(body);
                    }
                    if let Some(embeds) = super::embeds::under_message(s, m.id, &m.body, p) {
                        content = content.child(embeds);
                    }
                    if image_only && edited {
                        content = content.child(markdown::edited_mark(p));
                    }
                }
                // Under the text, and still there while it's edited.
                let files = Item::of_channel(server.bookmark.id, m);
                if let Some(files) = attachments::under_message(s, &format!("msg-{id}"), files, p) {
                    content = content.child(files);
                }
                if let Some(chips) = super::reactions::under_message(s, server, m, active, p) {
                    content = content.child(chips);
                }
                let pings_me = server.mentions_me(m);
                let key = crate::replies::row_key(m.id);
                let mut msg =
                    col().key(key.clone()).w_full().gap(2.0).px(8.0).py(2.0).radius(6.0).hover_fill(if pings_me {
                        p.mention_row_hover
                    } else {
                        p.hover
                    });
                if let Some(answers) = &m.reply {
                    msg = msg.child(reply::channel_preview(s, server, m, answers, p));
                }
                msg = msg
                    .child(row().w_full().gap(12.0).child(pic).child(content))
                    .on_hover_change(move |s: &mut State, inside, _: &mut Tx| s.hover_message(id, inside))
                    .on_secondary_press(move |s: &mut State, at, tx: &mut Tx| s.message_menu(channel, id, at, tx));
                if pings_me {
                    msg = msg.fill(p.mention_row).border_sides([0.0, 0.0, 0.0, 2.0], p.accent);
                }
                if s.replies.flashing(&key, now) {
                    msg = msg.fill(p.flash);
                }
                let can_reply = online && may_send && server.supports(crate::replies::SINCE);
                let can_edit = server.can_edit(m) && !s.is_editing(channel, id);
                let can_delete = server.can_delete(m);
                let can_react = server.can_react(channel);
                // Pin or unpin, as it is now.
                let pin = server.can_pin(channel).then_some(m.pinned.is_some());
                if active && (can_react || can_reply || can_edit || can_delete || pin.is_some()) {
                    let reacting = reacting_to == Some(id);
                    let actions =
                        message_actions(channel, id, [can_react, can_reply, can_edit, can_delete], pin, reacting, p);
                    msg = msg.child(actions.pin(None, Some(-14.0), Some(12.0), None));
                }
                msg
            };
            messages = messages.child(s.rows.rows(list, &rows, stop, key, message));
        }
        Some(_) => messages = messages.child(text("No messages yet. Say hello.").font(theme::BODY).color(p.faint)),
        None if server.status == Status::Online => {
            messages = messages.child(text("Loading…").font(theme::BODY).color(p.faint))
        }
        None => {}
    }

    let placeholder = match channel {
        None => "Not connected".to_owned(),
        Some(_) if online && server.timed_out() => "You're timed out".to_owned(),
        // One line beside the call, which is above it with the name.
        Some(_) if beside_call && online && !may_send => "You can't write here".to_owned(),
        Some(_) if beside_call => "Write a message".to_owned(),
        Some(_) if online && !may_send => "You don't have permission to send messages in this channel".to_owned(),
        Some(c) => format!("Message {}", voice_chat::name(c)),
    };
    let field = text_input(&s.draft, theme::BODY)
        .key(emoji_picker::COMPOSER)
        .label("Message")
        .placeholder(placeholder, p.faint)
        .color(p.text)
        .w_full()
        .padding(12.0)
        .disabled(!online || !may_send)
        .on_edit(|s: &mut State| &mut s.draft)
        .pill_inline_image(super::custom_emoji::pill_images(s))
        .pill_style(channel_links::pill_styles(server.links(), p))
        .on_input_key(|s: &mut State, event, tx| {
            s.typed(event);
            s.composer_key(event, tx)
                || s.command_key(event, tx)
                || s.mention_key(event, tx)
                || s.reply_key(event)
                || s.edit_last_message(event, tx)
        })
        .on_input_change(|s: &mut State, _: &mut Tx| s.draft_edited())
        .on_input_paste(|s: &mut State, content, _| s.paste_attachments(content))
        .on_submit(|s: &mut State, _| s.send_draft());
    let spot = s.channel_spot();
    let attach = spot.as_ref().and_then(|spot| attachments::attach_button(s, spot, online && may_send, p));
    // Shift+Return adds lines (for code blocks and quotes); the field grows up to 10 of them.
    let mut composer = row()
        .grow(1.0)
        .shrink()
        .min_h(44.0)
        .pr(5.0)
        .radius(10.0)
        .fill(p.surface)
        .children(attach.zip(spot.as_ref()).map(|(b, spot)| {
            let record = super::voice_messages::record_button(s, spot, online && may_send, p);
            row().h_full().pt(5.0).pl(5.0).child(b).child(record)
        }))
        .child(col().grow(1.0).shrink().child(rune::auto_grow(field, 1, 10)))
        .children(gif_picker::button(s, online && may_send, p).map(|b| col().h_full().pt(5.0).child(b)))
        .child(col().h_full().pt(5.0).child(emoji_picker::button(s, online && may_send, p)))
        .children(
            server
                .supports(crate::schedule::SINCE)
                .then(|| col().h_full().pt(5.0).child(super::schedule::button(s, online && may_send, p))),
        );
    // Replying: the "Replying to" bar sits on top of the message box, joined to it.
    if let Some(bar) = reply::channel_bar(s, server, p).filter(|_| online && may_send) {
        composer = col().grow(1.0).shrink().child(bar).child(composer.w_full().corners([0.0, 0.0, 10.0, 10.0]));
    }

    let mut body = col().key("chat").grow(1.0).shrink().h_full().fill(p.bg).child(header).child(separator(p));
    if voice.is_some() {
        body = body.child(super::voice_chat::audience(p));
    }
    if let Some(notice) = &server.notice {
        body = body.child(text(notice.clone()).font(theme::LABEL).color(p.warn).px(16.0).py(6.0));
    }
    let composer = composer.key(emoji_picker::COMPOSER_BOX);
    let mut composer_row = row().key("chat/compose").w_full().px(16.0).pb(16.0).gap(8.0).child(composer);
    let mut cooldown = super::slow_mode::composer_badge(s, server, p);
    if !beside_call {
        composer_row = composer_row.children(cooldown.take());
    }
    let scroll = col()
        .key(CHAT_SCROLL)
        .w_full()
        .grow(1.0)
        .shrink()
        .scroll(ScrollSpec { stick_bottom: true })
        .scroll_edge_fade(16.0)
        .child(messages);
    body = body
        .children(super::mentions::bar(s, p))
        .children(automod::bar(s, server, p))
        .child(s.rows.watch(CHAT_SCROLL, scroll))
        .children(super::search::detached_bar(s, p))
        .child(crate::typing::indicator(server, p))
        .children(super::schedule::list(s, server, p))
        .children(spot.as_ref().and_then(|spot| attachments::tray(s, spot, p)))
        .children(integrations::status(s, server, p))
        // No room next to the message box there.
        .children(cooldown.map(|badge| row().w_full().px(16.0).pb(8.0).child(badge)))
        .children(super::timeouts::notice(server, p).filter(|_| online))
        .child(composer_row);
    if let (Some(spot), Some(c)) = (&spot, channel) {
        body = attachments::drop_target(body).children(attachments::drop_hint(s, spot, &voice_chat::name(c), p));
    }
    if let Some(popup) = emoji_picker::autocomplete(s, p) {
        body = body.child(popup);
    }
    // Who an `@` could mean, or which of several a name in the draft meant, above the message box.
    let mentions = if !(online && may_send) {
        None
    } else if let Some(who) = s.who_picker() {
        Some(who_list(s, server, who, p))
    } else {
        s.suggestions().map(|list| suggestion_list(s, server, &list, p))
    };
    if let Some(popup) = mentions {
        body = body.child(popup.w((room - 32.0).min(440.0)).anchored(
            super::voice_messages::lists_above(s),
            Side::Top,
            Align::Start,
            8.0,
        ));
    }
    if let Some(list) = s.command_list().filter(|_| online && may_send) {
        let popup = integrations::command_list(&list, p);
        body = body.child(popup.anchored(super::voice_messages::lists_above(s), Side::Top, Align::Start, 8.0));
    }
    // Beside a call they leave its header free, under the title bar.
    let picker_h = if beside_call { window_h - 160.0 } else { f32::INFINITY };
    body.children(emoji_picker::picker(s, p, picker_h))
        .children(gif_picker::picker(s, p, picker_h))
        .children(super::schedule::menu(s, p))
        .children(super::pins::panel(s, server, room, p))
}

/// Height of one row in the `@` and "who did you mean" lists.
pub(super) const POPUP_ROW: f32 = 40.0;

/// The floating card both lists sit in: a heading, then rows that scroll past
/// [`compose::VISIBLE_SUGGESTIONS`].
pub(super) fn popup_card(key: &str, label: &str, heading: El, rows: Vec<El>, p: &Palette) -> El {
    let shown = rows.len().min(compose::VISIBLE_SUGGESTIONS) as f32;
    let mut list = col().w_full().gap(1.0);
    for r in rows {
        list = list.child(r);
    }
    col()
        .key(key.to_owned())
        .role("listbox")
        .label(label.to_owned())
        .padding(6.0)
        .gap(2.0)
        .radius(10.0)
        .fill(p.surface)
        .border(1.0, p.separator)
        .shadow(4.0, 16.0, Color::BLACK.alpha(0.35))
        .child(heading)
        .child(
            col()
                .key(format!("{key}/scroll"))
                .w_full()
                .h(shown * (POPUP_ROW + 1.0))
                .scroll(ScrollSpec::default())
                .child(list),
        )
}

/// A row in either list with an `@` badge instead of a picture, for `@everyone`, `@here` and
/// "everyone called …".
fn group_row(key: String, label: String, aside: String, picked: bool, p: &Palette) -> El {
    row()
        .key(key)
        .role("option")
        .label(label.clone())
        .w_full()
        .h(POPUP_ROW)
        .px(8.0)
        .gap(10.0)
        .center_y()
        .radius(6.0)
        .fill(if picked { p.selected } else { Color::TRANSPARENT })
        .hover_fill(if picked { p.selected } else { p.hover })
        .child(
            el().size(26.0, 26.0)
                .radius(13.0)
                .fill(p.raised)
                .center()
                .child(text("@").font(theme::TITLE).color(p.muted)),
        )
        .child(text(label).font(theme::BODY).color(p.text).single_line().grow(1.0).shrink())
        .child(text(aside).font(theme::LABEL).color(p.faint).single_line().shrink())
}

/// A person in either list: picture, name in their role colour, and what tells them apart.
#[allow(clippy::too_many_arguments)]
fn person_row(
    s: &State,
    server: &Server,
    key: String,
    user: Option<&UserInfo>,
    name: &str,
    aside: String,
    picked: bool,
    p: &Palette,
) -> El {
    let mut item = row()
        .key(key)
        .role("option")
        .label(name.to_owned())
        .w_full()
        .h(POPUP_ROW)
        .px(8.0)
        .gap(10.0)
        .center_y()
        .radius(6.0)
        .fill(if picked { p.selected } else { Color::TRANSPARENT })
        .hover_fill(if picked { p.selected } else { p.hover });
    if let Some(u) = user {
        item = item.child(user_picture(s, u, 26.0, false, p));
    }
    item.child(
        names::colored(text(name.to_owned()).font(theme::BODY), user.and_then(|u| server.name_color(&u.roles)), p.text)
            .single_line()
            .grow(1.0)
            .shrink(),
    )
    .child(text(aside).font(theme::LABEL).color(p.faint).single_line().shrink())
}

/// A role in either list: a dot in its colour, `@Role`, and how many hold it online.
fn role_row(server: &Server, key: String, id: RoleId, picked: bool, p: &Palette) -> El {
    let role = server.role(id);
    let name = role.map_or("deleted role", |r| r.name.as_str());
    let color = role.and_then(|r| r.name_color());
    let first = color.map(|c| Color::srgb(c.first()));
    let online = server.people().iter().filter(|u| u.roles.contains(&id)).count();
    row()
        .key(key)
        .role("option")
        .label(format!("@{name} role"))
        .w_full()
        .h(POPUP_ROW)
        .px(8.0)
        .gap(10.0)
        .center_y()
        .radius(6.0)
        .fill(if picked { p.selected } else { Color::TRANSPARENT })
        .hover_fill(if picked { p.selected } else { p.hover })
        .child(
            el().size(26.0, 26.0)
                .radius(13.0)
                .fill(first.map_or(p.raised, |c| c.alpha(0.22)))
                .center()
                .child(text("@").font(theme::TITLE).color(first.unwrap_or(p.muted))),
        )
        .child(
            names::colored(text(format!("@{name}")).font(theme::BODY), color, p.text).single_line().grow(1.0).shrink(),
        )
        .child(
            text(if online == 1 { "Role · 1 online".to_owned() } else { format!("Role · {online} online") })
                .font(theme::LABEL)
                .color(p.faint)
                .single_line()
                .shrink(),
        )
}

/// What sets someone apart from others with their name: their top role and the start of their
/// UID. Just `@name` when the name is theirs alone (unless `always`).
fn tell_apart(server: &Server, u: &UserInfo, always: bool) -> String {
    if !always && !server.name_is_shared(u) {
        return format!("@{}", u.nickname);
    }
    let uid: String = u.uid.chars().take(8).collect();
    match server.top_role_name(u) {
        Some(role) => format!("{role} · {uid}…"),
        None => format!("{uid}…"),
    }
}

/// Who an `@` in the message box could mean, each person listed even when names repeat, or which
/// channel a `#` could. Up and Down move, Tab or Enter picks, Escape closes, or click one.
fn suggestion_list(s: &State, server: &Server, list: &crate::state::Suggestions, p: &Palette) -> El {
    let channels = matches!(list.items.first(), Some(Pick::Channel { .. }));
    let (heading, sign, label) = if channels {
        ("Channels", '#', "Channels to link to")
    } else {
        ("Mention", '@', "People and roles to mention")
    };
    let heading =
        text(if list.query.is_empty() { heading.to_owned() } else { format!("Matching {sign}{}", list.query) })
            .font(theme::SECTION)
            .color(p.faint)
            .px(8.0)
            .py(4.0);
    let mut rows = Vec::new();
    for (i, item) in list.items.iter().enumerate() {
        let key = format!("chat/suggestion-{i}");
        let picked = i == list.picked;
        let row_el = match item {
            Pick::Person { uid, nickname } => {
                let user = server.user_by_uid(uid);
                let aside = user.map_or(format!("@{nickname}"), |u| tell_apart(server, u, false));
                person_row(s, server, key, user, nickname, aside, picked, p)
            }
            Pick::Role { id, .. } => role_row(server, key, *id, picked, p),
            Pick::Mass(m) => {
                let what = match m {
                    MassMention::Everyone => "Notify everyone on the server",
                    MassMention::Here => "Notify everyone online now",
                };
                group_row(key, format!("@{}", m.word()), what.to_owned(), picked, p)
            }
            Pick::Channel { id, .. } => match server.channel(*id) {
                Some(c) => channel_links::suggestion(server, key, c, picked, p),
                None => continue,
            },
        };
        let (at, pick) = (list.at, item.clone());
        rows.push(row_el.on_press(move |s: &mut State, tx: &mut Tx| {
            s.accept_mention(at, &pick);
            tx.focus("chat/composer", false);
        }));
    }
    popup_card("chat/suggestions", label, heading, rows, p)
}

/// "Who did you mean by @name?": a name in the draft fits several people online, or a person and
/// a role, so sending waits for a pick. Up and Down move, Enter picks, Escape goes back to
/// editing.
fn who_list(s: &State, server: &Server, who: &WhoPicker, p: &Palette) -> El {
    let people = who.options.iter().filter(|t| matches!(t, Target::Person(_))).count();
    let explain = if people == who.options.len() {
        format!("{people} people online are called {}. Pick one, or ping them all.", who.name)
    } else {
        format!("{} is a role as well as a name. Pick one, or ping them all.", who.name)
    };
    let heading = col()
        .w_full()
        .px(8.0)
        .py(4.0)
        .gap(2.0)
        .child(text(format!("Who did you mean by @{}?", who.name)).font(theme::TITLE).color(p.text))
        .child(text(explain).font(theme::LABEL).color(p.faint).w_full().wrap());
    let mut rows = Vec::new();
    for (i, target) in who.options.iter().enumerate() {
        let key = format!("chat/who-{i}");
        let picked = i == who.picked;
        let row_el = match target {
            Target::Person(uid) => {
                let user = server.user_by_uid(uid);
                let name = user.map_or(who.name.as_str(), |u| u.nickname.as_str());
                let aside = user.map_or_else(
                    || format!("{}…", uid.chars().take(8).collect::<String>()),
                    |u| tell_apart(server, u, true),
                );
                person_row(s, server, key, user, name, aside, picked, p)
            }
            Target::Role(id) => role_row(server, key, *id, picked, p),
        };
        rows.push(row_el.on_press(move |s: &mut State, tx: &mut Tx| {
            s.choose_who(i);
            tx.focus("chat/composer", false);
        }));
    }
    let all = who.options.len();
    let (label, aside) = if people == all {
        (format!("Everyone called {}", who.name), format!("{all} people"))
    } else {
        ("All of them".to_owned(), format!("{all} pings"))
    };
    rows.push(group_row(format!("chat/who-{all}"), label, aside, who.picked == all, p).on_press(
        move |s: &mut State, tx: &mut Tx| {
            s.choose_who(all);
            tx.focus("chat/composer", false);
        },
    ));
    popup_card("chat/who", "Who did you mean", heading, rows, p)
}

/// The hover toolbar on a message, Discord-style: add a reaction, reply, pin (`pinned` says whether
/// it is, `None` if you can't), edit (your own), and delete, which asks first unless Shift is
/// held. `reacting` while the picker reacts to it.
fn message_actions(
    channel: ChannelId,
    id: MessageId,
    [react, reply, edit, delete]: [bool; 4],
    pinned: Option<bool>,
    reacting: bool,
    p: &Palette,
) -> El {
    let mut bar = row()
        .key(format!("msg-{id}/actions"))
        .padding(2.0)
        .gap(2.0)
        .radius(8.0)
        .fill(p.surface)
        .border(1.0, p.separator)
        .shadow(2.0, 8.0, Color::BLACK.alpha(0.3));
    if react {
        let key = crate::reactions::button_key(id);
        let button = icon_button(&key, &icons::ADD_REACTION, "Add reaction", p.muted, p)
            .size(28.0, 28.0)
            .fill(if reacting { p.selected } else { Color::TRANSPARENT })
            .on_press(move |s: &mut State, tx: &mut Tx| s.open_reaction_picker(channel, id, key.clone(), tx));
        bar = bar.child(button);
    }
    if reply {
        bar = bar.child(
            reply::button(format!("msg-{id}/reply-button"), p)
                .on_press(move |s: &mut State, tx: &mut Tx| s.reply_to(channel, id, tx)),
        );
    }
    if let Some(pinned) = pinned {
        let (help, color) = if pinned { ("Unpin message", p.accent) } else { ("Pin message", p.muted) };
        bar = bar.child(
            icon_button(&format!("msg-{id}/pin"), &icons::PIN, help, color, p)
                .size(28.0, 28.0)
                .on_press(move |s: &mut State, _: &mut Tx| s.set_pinned(channel, id, !pinned)),
        );
    }
    if edit {
        bar = bar.child(
            icon_button(&format!("msg-{id}/edit"), &icons::EDIT, "Edit message", p.muted, p)
                .size(28.0, 28.0)
                .on_press(move |s: &mut State, tx: &mut Tx| s.start_editing(channel, id, tx)),
        );
    }
    if delete {
        bar = bar.child(
            icon_button(
                &format!("msg-{id}/delete"),
                &icons::TRASH,
                "Delete message (Shift+click: no confirmation)",
                p.danger,
                p,
            )
            .size(28.0, 28.0)
            .on_press(move |s: &mut State, tx: &mut Tx| s.request_delete_message(channel, id, tx.mods().shift)),
        );
    }
    bar
}

/// A message being edited, in place of its text: a field like the message box, and how to
/// leave it. Enter saves and Shift+Enter adds a line, as in the message box.
fn edit_box(s: &State, p: &Palette) -> El {
    let links = s.current().map(|s| s.links());
    let mut field = text_input(&s.edit.field, theme::BODY)
        .key(crate::editing::FIELD)
        .label("Edit message")
        .color(p.text)
        .w_full()
        .padding(10.0)
        .on_edit(|s: &mut State| &mut s.edit.field)
        .on_input_key(|s: &mut State, event, tx| s.edit_key(event, tx))
        .on_submit(|s: &mut State, tx: &mut Tx| s.save_edit(tx));
    if let Some(links) = links {
        field = field.pill_style(channel_links::pill_styles(links, p));
    }
    let link = |key: &str, label: &str| {
        text(label.to_owned()).key(key.to_owned()).font(theme::LABEL).color(p.link).role("button")
    };
    let hint = row()
        .gap(4.0)
        .pt(2.0)
        .child(text("Escape to").font(theme::LABEL).color(p.faint))
        .child(link("chat/edit-cancel", "cancel").on_press(|s: &mut State, tx: &mut Tx| s.cancel_edit(tx)))
        .child(text("· Enter to").font(theme::LABEL).color(p.faint))
        .child(link("chat/edit-save", "save").on_press(|s: &mut State, tx: &mut Tx| s.save_edit(tx)));
    col()
        .key("chat/edit-box")
        .w_full()
        .pt(2.0)
        .gap(4.0)
        .child(el().w_full().radius(8.0).fill(p.surface).child(rune::auto_grow(field, 1, 10)))
        .child(hint)
}

// ---------------------------------------------------------------------------------------------
// Members

const MEMBERS_WIDTH: f32 = 232.0;

/// One row per person, however many devices they're on (see [`Server::people`]).
fn members(s: &State, server: &Server, p: &Palette) -> El {
    let list = col()
        .key(MEMBERS)
        .w(MEMBERS_WIDTH)
        .h_full()
        .fill(p.sidebar)
        .px(8.0)
        .py(8.0)
        .gap(1.0)
        .scroll(ScrollSpec::default());
    let offline = server.offline_members();
    let mut rows = MemberRows::default();
    // Someone whose card is open stays beside it.
    let card = s.profile_card.as_ref().and_then(|c| c.anchor.strip_prefix("member-"));
    // Discord-style: a section per hoisted role, highest first, then everyone else.
    let mut sections: Vec<(Option<RoleId>, String, Vec<&UserInfo>)> = server
        .sorted_roles()
        .into_iter()
        .filter(|r| r.hoist && !r.is_everyone())
        .map(|r| (Some(r.id), r.name.clone(), Vec::new()))
        .collect();
    sections.push((None, "Online".to_owned(), Vec::new()));
    // One row per person, however many devices they use. Someone invisible only reaches us while
    // in voice; the voice channel shows them, and here they look offline like anyone else.
    for u in server.people().into_iter().filter(|u| server.is_me(u) || u.shown_presence() != Presence::Invisible) {
        let under = hoisted_role(&server.roles, &u.roles).map(|r| r.id);
        if let Some(section) = sections.iter_mut().find(|(id, ..)| *id == under) {
            section.2.push(u);
        }
    }
    for (id, title, mut users) in sections {
        if users.is_empty() {
            continue;
        }
        users.sort_by_cached_key(|u| (u.nickname.to_lowercase(), u.session));
        let count = users.len();
        rows.push(id.unwrap_or(0) as u128, None, false, move || {
            section(&format!("{title} — {count}"), p)
                .key(format!("members/section-{}", id.map_or("online".into(), |id| id.to_string())))
        });
        let card = card.and_then(|session| session.parse().ok());
        for u in users {
            rows.push(0, Some(MEMBER_H), card == Some(u.session), move || member_row(s, server, u, p));
        }
    }
    offline_members(s, server, &offline, card, &mut rows, p);
    let of = List {
        name: MEMBERS,
        of: server.bookmark.id,
        width: MEMBERS_WIDTH,
        // The gap before the spacer, and the padding.
        below: 9.0,
        from_bottom: false,
    };
    let rows = s.rows.rows(of, &rows.rows, |_| false, |_| String::new(), |i| rows.build[i]());
    s.rows.watch(MEMBERS, list.child(rows).child(spacer()))
}

/// The member list's scrolling element.
const MEMBERS: &str = "members";

/// Height of a person in the member list.
const MEMBER_H: f32 = 42.0;

/// The member list from top to bottom, and how each row is built if it is.
#[derive(Default)]
struct MemberRows<'a> {
    rows: Vec<Row>,
    build: Vec<Box<dyn Fn() -> El + 'a>>,
}

impl<'a> MemberRows<'a> {
    /// `id` tells apart the rows without a fixed height.
    fn push(&mut self, id: u128, height: Option<f32>, keep: bool, build: impl Fn() -> El + 'a) {
        let gap = if self.rows.is_empty() { 0.0 } else { 1.0 };
        self.rows.push(Row { id, gap, height, look: 0, keep });
        self.build.push(Box::new(build));
    }
}

/// Most offline members the list draws; the rest are only counted.
const OFFLINE_SHOWN: usize = 200;

/// Everyone who has connected before and shows as offline now, by name, under a header that
/// folds. Nothing until the server has sent the list (older servers send it only to people who
/// manage roles).
fn offline_members<'a>(
    s: &'a State,
    server: &'a Server,
    offline: &'a [&'a Member],
    card: Option<&str>,
    rows: &mut MemberRows<'a>,
    p: &'a Palette,
) {
    if offline.is_empty() {
        return;
    }
    let folded = server.offline_collapsed;
    rows.push(u128::MAX, None, false, move || {
        row()
            .key("members/section-offline")
            .role("button")
            .label(if folded { "Show offline members" } else { "Hide offline members" })
            .w_full()
            .pt(14.0)
            .pb(4.0)
            .px(8.0)
            .gap(4.0)
            .center_y()
            .child(
                text(format!("Offline — {}", offline.len()).to_uppercase())
                    .font(theme::SECTION)
                    .color(p.faint)
                    .single_line()
                    .shrink(),
            )
            .child(icon(&icons::CHEVRON_DOWN, 14.0).color(p.faint).rotate(if folded { -FRAC_PI_2 } else { 0.0 }))
            .on_press(|s: &mut State| s.toggle_offline_members())
    });
    if folded {
        return;
    }
    let now = crate::state::unix_now();
    let card = card.and_then(|uid| uid.strip_prefix("offline-"));
    for m in offline.iter().take(OFFLINE_SHOWN) {
        rows.push(0, Some(MEMBER_H), card == Some(&m.uid), move || offline_row(s, server, m, now, p));
    }
    if offline.len() > OFFLINE_SHOWN {
        rows.push(u128::MAX - 1, None, false, move || {
            text(format!("and {} more", offline.len() - OFFLINE_SHOWN))
                .font(theme::LABEL)
                .color(p.faint)
                .px(8.0)
                .py(6.0)
        });
    }
}

/// Someone offline: picture and name, faded, their card (what the server remembers) on click, and
/// their menu on right-click.
fn offline_row(s: &State, server: &Server, m: &Member, now: i64, p: &Palette) -> El {
    let key = format!("member-offline-{}", m.uid);
    let name = text(m.nickname.clone()).font(theme::BODY);
    let name = names::colored(name, server.name_color(&m.roles), p.text).single_line().truncate_fade().dim(0.45);
    let icon =
        role_icon::of(s, server, &m.roles, role_icon::MEMBER_SIZE, format!("{key}/role-icon")).map(|i| i.dim(0.45));
    let (uid, nickname, anchor) = (m.uid.clone(), m.nickname.clone(), key.clone());
    let menu_uid = uid.clone();
    row()
        .key(key)
        .role("button")
        .label(format!("{}, offline", m.nickname))
        .w_full()
        .h(MEMBER_H)
        .px(8.0)
        .gap(10.0)
        .center_y()
        .radius(6.0)
        .hover_fill(p.hover)
        .help(format!("Last seen {}", super::members::ago(now - m.last_seen)))
        .child(widgets::picture(s, m.avatar, &m.nickname, &m.uid, 32.0, false, p).dim(0.45))
        .child(role_icon::after(name, icon).grow(1.0).shrink())
        .children(super::timeouts::badge(server, &m.uid, p))
        .on_press(move |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.open_offline_card(uid.clone(), nickname.clone(), anchor.clone(), Side::Left)
        })
        .on_secondary_press(move |s: &mut State, at, tx: &mut Tx| s.member_menu(menu_uid.clone(), at, tx))
}

fn member_row(s: &State, server: &Server, u: &UserInfo, p: &Palette) -> El {
    let name = text(u.nickname.clone()).font(theme::BODY);
    let name = names::colored(name, server.name_color(&u.roles), p.text).single_line().truncate_fade();
    let icon = role_icon::of(s, server, &u.roles, role_icon::MEMBER_SIZE, format!("member-{}/role-icon", u.session));
    let mut r = row()
        .key(format!("member-{}", u.session))
        .w_full()
        .h(MEMBER_H)
        .px(8.0)
        .gap(10.0)
        .center_y()
        .radius(6.0)
        .hover_fill(p.hover)
        .help(format!("UID {}", u.uid))
        // No speaking ring here: the voice tree in the sidebar already shows who's talking.
        .child(user_picture_presence(s, u, 32.0, false, p.sidebar, p))
        .child(role_icon::after(name, icon).grow(1.0).shrink());
    r = r.children(super::timeouts::badge(server, &u.uid, p));
    if let Some(badges) = voice_badges(u.voice, server.may_speak(u), p) {
        r = r.child(badges);
    }
    let anchor = format!("member-{}", u.session);
    r.role("button").on_press(on_profile(u.session, anchor, Side::Left)).on_secondary_press(on_user_menu(u.session))
}
