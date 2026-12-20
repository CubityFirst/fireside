//! A server: channel sidebar | chat | member list.

use std::f32::consts::FRAC_PI_2;

use fireside_proto::{Category, CategoryId, Channel, ChannelKind, TextMessage, UserInfo};
use rune::{
    Color, DragPayload, El, PayloadHover, PointerPress, ScrollSpec, Side, Tx, col, el, icon, row, spacer, text,
    text_input,
};

use super::widgets::{self, Kind, button, icon_button, section, separator, user_picture, voice_badges};
use super::{emoji, emoji_picker, gif_picker, markdown};
use crate::channel_admin::{CategoryDrag, ChannelDrag, DialogKind, Dragged, DropSlot};
use crate::icons;
use crate::state::{Server, ServerTab, State, Status, UserTab};
use crate::theme::{self, Palette};

pub fn page(s: &State, p: &Palette) -> El {
    let Some(server) = s.current() else { return el() };
    // A stream you're watching here takes the chat's place, and the member list's room.
    let stage = super::screen_share::stage_for(s, server, p);
    let watching = stage.is_some();
    let main = stage.unwrap_or_else(|| chat(s, server, p));
    let mut page = row().w_full().h_full().child(sidebar(s, server, p)).child(main);
    if server.status == Status::Online && !watching {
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
fn continues_group(before: &TextMessage, m: &TextMessage) -> bool {
    before.author_uid == m.author_uid && (0..GROUP_WINDOW_SECS).contains(&(m.sent_at - before.sent_at))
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
                let tab =
                    if s.current().is_some_and(|sv| sv.is_admin()) { ServerTab::Overview } else { ServerTab::Local };
                s.open_server_settings(tab)
            },
        ));

    let mut list = col().key("channels").w_full().py(6.0).px(8.0).gap(1.0);
    if server.status == Status::Online {
        list = channel_list(s, list, server, p);
    } else {
        let msg = match &server.status {
            Status::Connecting => "Connecting…".to_owned(),
            Status::Failed(reason) => format!("Couldn't connect: {reason}"),
            _ => "Offline".to_owned(),
        };
        list = list.child(text(msg).font(theme::BODY).color(p.muted).w_full().wrap().padding(8.0));
        if !matches!(server.status, Status::Connecting) {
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

fn channel_row(key: String, glyph: &'static rune::Icon, name: &str, active: bool, selected: bool, p: &Palette) -> El {
    row()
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
                .font(theme::BODY)
                .color(if selected || active { p.text } else { p.muted })
                .single_line(),
        )
}

fn channel_list(s: &State, mut list: El, server: &Server, p: &Palette) -> El {
    let admin = server.is_admin();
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
            block = block.child(category_header(c, collapsed, admin, into, p));
        }

        let mut index = 0;
        for c in &section.channels {
            let is_dragged = Some(c.id) == dragged_channel;
            let shown = !collapsed || server.text_channel == Some(c.id) || server.my_voice_channel() == Some(c.id);
            if shown {
                if !is_dragged && channel_line(index) {
                    block = block.child(drop_line(p));
                }
                let mut item = channel_item(s, server, c, admin, p);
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
        if admin && let Some(id) = category {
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

/// A category's header: fold it, right-click for options, drag it (admins).
fn category_header(c: &Category, collapsed: bool, admin: bool, highlight: bool, p: &Palette) -> El {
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
    if admin {
        header = header
            .child(
                icon_button(&format!("category-{id}/new"), &icons::PLUS, "Create channel", p.faint, p)
                    .size(22.0, 22.0)
                    .on_press(move |s: &mut State| s.open_channel_dialog(DialogKind::NewChannel(Some(id)))),
            )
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

/// A channel row, plus who's in it for voice channels. Right-click for options; admins drag it.
fn channel_item(s: &State, server: &Server, c: &Channel, admin: bool, p: &Palette) -> El {
    let id = c.id;
    let mut row_el = match c.kind {
        ChannelKind::Text => {
            channel_row(format!("channel-{id}"), &icons::HASH, &c.name, false, server.text_channel == Some(id), p)
                .label(format!("{} text channel", c.name))
                .on_press(move |s: &mut State| s.select_text_channel(id))
        }
        ChannelKind::Voice => {
            let here = server.my_voice_channel() == Some(id);
            channel_row(format!("channel-{id}"), &icons::SPEAKER, &c.name, here, false, p)
                .label(format!("{} voice channel", c.name))
                .help(format!(
                    "{} · {} kbps. {}",
                    c.voice.codec.label(),
                    c.voice.bitrate / 1000,
                    if here { "Press to leave" } else { "Press to join" }
                ))
                .on_press(move |s: &mut State| s.toggle_voice(id))
        }
    };
    row_el = row_el.on_secondary_press(move |s: &mut State, at, tx: &mut Tx| s.channel_menu(id, at, tx));
    if admin {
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
                .child(user_picture(s, u, 22.0, speaking(s, server, u), p))
                .child(text(u.nickname.clone()).font(theme::LABEL).color(p.muted).single_line().grow(1.0).shrink());
            r = super::screen_share::voice_user(s, server, u.session, r, p);
            if let Some(badges) = voice_badges(u.voice, p) {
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
    if admin {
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
                    .child(super::screen_share::share_button(s, p))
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
            .children(super::screen_share::sharing_row(s, p))
            .child(separator(p));
    }
    let muted = s.settings.self_mute || s.settings.self_deaf;
    let deaf = s.settings.self_deaf;
    // Server-applied state on whichever server you're in voice on.
    let enforced = s.voice_server().and_then(|sv| sv.me()).map(|u| u.voice).unwrap_or_default();
    let mic_color = if enforced.server_mute || muted { p.danger } else { p.muted };
    let deaf_color = if enforced.server_deaf || deaf { p.danger } else { p.muted };
    let me = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(
            row()
                .key("me/profile")
                .role("button")
                .label("Your profile")
                .grow(1.0)
                .shrink()
                .gap(8.0)
                .px(4.0)
                .py(4.0)
                .radius(8.0)
                .center_y()
                .hover_fill(p.hover)
                .child(widgets::picture(s, s.me.avatar, &s.me.nickname, &s.me.uid, 32.0, s.local_speaking, p))
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .child(text(s.me.nickname.clone()).font(theme::LABEL).color(p.text).single_line())
                        .child(
                            text(format!("Level {}", s.me.security_level))
                                .font(theme::SECTION)
                                .color(p.faint)
                                .single_line(),
                        ),
                )
                .on_press(|s: &mut State, tx: &mut Tx| {
                    tx.instant();
                    s.open_my_card("me/profile".into())
                }),
        )
        .child(
            icon_button(
                "me/mute",
                if muted || enforced.server_mute { &icons::MIC_OFF } else { &icons::MIC },
                if enforced.server_mute {
                    "Muted by the server"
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

fn chat(s: &State, server: &Server, p: &Palette) -> El {
    let channel = server.text_channel.and_then(|id| server.channel(id));
    // The channel's topic, or the server's message of the day when it has none.
    let motd = match channel.map(|c| c.topic.clone()).filter(|t| !t.is_empty()) {
        Some(topic) => topic,
        None => server.info.as_ref().map(|i| i.motd.clone()).unwrap_or_default(),
    };

    let mut header = row().key("chat/header").h(48.0).w_full().px(16.0).gap(10.0).center_y();
    if let Some(c) = channel {
        header = header
            .child(icon(&icons::HASH, 20.0).color(p.faint))
            .child(text(c.name.clone()).font(theme::TITLE).color(p.text).single_line());
        if let Some(badge) = super::slow_mode::header_badge(c, p) {
            header = header.child(badge);
        }
    }
    if !motd.is_empty() {
        header = header
            .child(el().w(1.0).h(20.0).fill(p.separator))
            .child(text(motd).font(theme::LABEL).color(p.faint).single_line().grow(1.0).shrink());
    }

    // No bottom padding: the typing indicator's row sits under the last message.
    let mut messages = col().w_full().gap(16.0).px(16.0).pt(16.0);
    match channel.and_then(|c| server.messages.get(&c.id)) {
        Some(list) if !list.is_empty() => {
            // Runs of messages from one author stack under a single avatar and name: each run
            // is a tight column, and the runs keep the wider spacing between them.
            let mut group: Option<El> = None;
            let mut prev: Option<&TextMessage> = None;
            for m in list {
                let continues = prev.is_some_and(|before| continues_group(before, m));
                prev = Some(m);
                let (pic, mut content) = if continues {
                    // Line the text up under the first message's, past the avatar's column.
                    (el().w(38.0), col().grow(1.0).shrink().gap(3.0))
                } else {
                    // Show the live avatar when the author is online.
                    let author = server.users.iter().find(|u| u.uid == m.author_uid);
                    let mut pic = match author {
                        Some(u) => user_picture(s, u, 38.0, false, p),
                        None => widgets::picture(s, None, &m.author_nickname, &m.author_uid, 38.0, false, p),
                    };
                    let mut name = text(author.map_or(m.author_nickname.clone(), |u| u.nickname.clone()))
                        .font(theme::TITLE)
                        .color(p.text);
                    // Authors open their card; offline ones show what the server remembers.
                    let session = author.map(|u| u.session);
                    let (pic_key, name_key) = (format!("msg-{}/avatar", m.id), format!("msg-{}/author", m.id));
                    pic = pic.key(pic_key.clone()).role("button").on_press(on_author(session, m, pic_key));
                    name = name.key(name_key.clone()).role("button").on_press(on_author(session, m, name_key));
                    (pic, col().grow(1.0).shrink().gap(3.0).child(row().child(name)))
                };
                // Markdown, or big emoji when that's all the message is.
                let custom = super::custom_emoji::of(s, server.bookmark.id);
                let is_custom = |name: &str| super::custom_emoji::find(custom, name).is_some();
                let body = match emoji::emoji_only_count(&m.body, is_custom) {
                    Some(1..=3) => markdown::jumbo(s, server.bookmark.id, &m.body),
                    _ => markdown::message(s, (server.bookmark.id, m.id), &m.body, p),
                };
                if !super::embeds::image_only(s, &m.body) {
                    content = content.child(body);
                }
                if let Some(embeds) = super::embeds::under_message(s, m.id, &m.body, p) {
                    content = content.child(embeds);
                }
                let msg = row().key(format!("msg-{}", m.id)).w_full().gap(12.0).child(pic).child(content);
                if !continues {
                    if let Some(done) = group.take() {
                        messages = messages.child(done);
                    }
                    group = Some(col().key(format!("msg-group-{}", m.id)).w_full().gap(4.0));
                }
                group = group.map(|g| g.child(msg));
            }
            if let Some(done) = group {
                messages = messages.child(done);
            }
        }
        Some(_) => messages = messages.child(text("No messages yet. Say hello.").font(theme::BODY).color(p.faint)),
        None if server.status == Status::Online => {
            messages = messages.child(text("Loading…").font(theme::BODY).color(p.faint))
        }
        None => {}
    }

    let online = server.status == Status::Online && channel.is_some();
    let placeholder = channel.map_or("Not connected".to_owned(), |c| format!("Message #{}", c.name));
    let field = text_input(&s.draft, theme::BODY)
        .key(emoji_picker::COMPOSER)
        .label("Message")
        .placeholder(placeholder, p.faint)
        .color(p.text)
        .w_full()
        .padding(12.0)
        .disabled(!online)
        .on_edit(|s: &mut State| &mut s.draft)
        .pill_inline_image(super::custom_emoji::pill_images(s))
        .on_input_key(|s: &mut State, event, tx| {
            s.typed(event);
            s.composer_key(event, tx)
        })
        .on_submit(|s: &mut State, _| s.send_draft());
    // Shift+Return adds lines (for code blocks and quotes); the field grows up to 10 of them.
    let composer = row()
        .grow(1.0)
        .shrink()
        .min_h(44.0)
        .pr(5.0)
        .radius(10.0)
        .fill(p.surface)
        .child(col().grow(1.0).shrink().child(rune::auto_grow(field, 1, 10)))
        .children(gif_picker::button(s, online, p).map(|b| col().h_full().pt(5.0).child(b)))
        .child(col().h_full().pt(5.0).child(emoji_picker::button(s, online, p)));

    let mut body = col().key("chat").grow(1.0).shrink().h_full().fill(p.bg).child(header).child(separator(p));
    if let Some(notice) = &server.notice {
        body = body.child(text(notice.clone()).font(theme::LABEL).color(p.warn).px(16.0).py(6.0));
    }
    body = body
        .child(
            col()
                .key("chat/messages")
                .w_full()
                .grow(1.0)
                .shrink()
                .scroll(ScrollSpec { stick_bottom: true })
                .scroll_edge_fade(16.0)
                .child(messages),
        )
        .child(crate::typing::indicator(server, p))
        .child({
            let composer_row = row().w_full().px(16.0).pb(16.0).gap(8.0).child(composer);
            match super::slow_mode::composer_badge(s, server, p) {
                Some(badge) => composer_row.child(badge),
                None => composer_row,
            }
        });
    if let Some(popup) = emoji_picker::autocomplete(s, p) {
        body = body.child(popup);
    }
    body.children(emoji_picker::picker(s, p)).children(gif_picker::picker(s, p))
}

// ---------------------------------------------------------------------------------------------
// Members

/// One row per person, however many devices they're on (see [`Server::people`]).
fn members(s: &State, server: &Server, p: &Palette) -> El {
    let people = server.people();
    let mut list = col()
        .key("members")
        .w(232.0)
        .h_full()
        .fill(p.sidebar)
        .px(8.0)
        .py(8.0)
        .gap(1.0)
        .scroll(ScrollSpec::default())
        .child(section(&format!("Online — {}", people.len()), p));
    for u in people {
        let mut name = row()
            .gap(6.0)
            .center_y()
            .grow(1.0)
            .shrink()
            .child(text(u.nickname.clone()).font(theme::BODY).color(p.text).single_line().shrink());
        if u.is_admin() {
            name = name.child(
                el().px(5.0)
                    .h(16.0)
                    .radius(4.0)
                    .center()
                    .fill(p.surface)
                    .child(text("ADMIN").font(theme::SECTION).color(p.accent)),
            );
        }
        let mut r = row()
            .key(format!("member-{}", u.session))
            .w_full()
            .h(42.0)
            .px(8.0)
            .gap(10.0)
            .center_y()
            .radius(6.0)
            .hover_fill(p.hover)
            .help(format!("UID {}", u.uid))
            // No speaking ring here: the voice tree in the sidebar already shows who's talking.
            .child(user_picture(s, u, 32.0, false, p))
            .child(name);
        if let Some(badges) = voice_badges(u.voice, p) {
            r = r.child(badges);
        }
        let anchor = format!("member-{}", u.session);
        list = list.child(
            r.role("button")
                .on_press(on_profile(u.session, anchor, Side::Left))
                .on_secondary_press(on_user_menu(u.session)),
        );
    }
    list.child(spacer())
}
