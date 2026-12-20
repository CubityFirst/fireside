//! A server: channel sidebar | chat | member list.

use fireside_proto::{ChannelKind, UserInfo};
use rune::{Color, El, PointerPress, ScrollSpec, Tx, col, el, icon, row, spacer, text, text_input};

use super::widgets::{self, Kind, button, icon_button, section, separator, user_picture, voice_badges};
use crate::icons;
use crate::state::{Server, ServerTab, State, Status, UserTab};
use crate::theme::{self, Palette};

pub fn page(s: &State, p: &Palette) -> El {
    let Some(server) = s.current() else { return el() };
    let mut page = row().w_full().h_full().child(sidebar(s, server, p)).child(chat(s, server, p));
    if server.status == Status::Online {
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
        .child(col().w_full().grow(1.0).shrink().scroll(ScrollSpec::default()).child(list))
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
    let my_voice = server.my_voice_channel();
    list = list.child(section("Text channels", p));
    for c in server.channels.iter().filter(|c| c.kind == ChannelKind::Text) {
        let id = c.id;
        list = list.child(
            channel_row(format!("channel-{id}"), &icons::HASH, &c.name, false, server.text_channel == Some(id), p)
                .label(format!("{} text channel", c.name))
                .on_press(move |s: &mut State| s.select_text_channel(id)),
        );
    }
    list = list.child(section("Voice channels", p));
    for c in server.channels.iter().filter(|c| c.kind == ChannelKind::Voice) {
        let here = my_voice == Some(c.id);
        let id = c.id;
        list = list.child(
            channel_row(format!("channel-{id}"), &icons::SPEAKER, &c.name, here, false, p)
                .label(format!("{} voice channel", c.name))
                .help(format!(
                    "{} · {} kbps. {}",
                    c.voice.codec.label(),
                    c.voice.bitrate / 1000,
                    if here { "Press to leave" } else { "Press to join" }
                ))
                .on_press(move |s: &mut State| s.toggle_voice(id)),
        );
        for u in server.users.iter().filter(|u| u.voice_channel == Some(c.id)) {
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
            if let Some(badges) = voice_badges(u.voice, p) {
                r = r.child(badges);
            }
            list = list.child(r.on_secondary_press(on_user_menu(u.session)));
        }
    }
    list
}

/// Bottom of the sidebar: voice connection, then you, with mute, deafen and settings.
fn user_panel(s: &State, p: &Palette) -> El {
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
                                .single_line(),
                        ),
                    )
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
                .label("Profile settings")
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
                    s.open_user_settings(UserTab::Profile)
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
    let motd = server.info.as_ref().map(|i| i.motd.clone()).unwrap_or_default();

    let mut header = row().key("chat/header").h(48.0).w_full().px(16.0).gap(10.0).center_y();
    if let Some(c) = channel {
        header = header
            .child(icon(&icons::HASH, 20.0).color(p.faint))
            .child(text(c.name.clone()).font(theme::TITLE).color(p.text).single_line());
    }
    if !motd.is_empty() {
        header = header
            .child(el().w(1.0).h(20.0).fill(p.separator))
            .child(text(motd).font(theme::LABEL).color(p.faint).single_line().grow(1.0).shrink());
    }

    let mut messages = col().w_full().gap(16.0).px(16.0).py(16.0);
    match channel.and_then(|c| server.messages.get(&c.id)) {
        Some(list) if !list.is_empty() => {
            for m in list {
                // Show the live avatar when the author is online.
                let author = server.users.iter().find(|u| u.uid == m.author_uid);
                let pic = match author {
                    Some(u) => user_picture(s, u, 38.0, false, p),
                    None => widgets::picture(s, None, &m.author_nickname, &m.author_uid, 38.0, false, p),
                };
                let name = author.map_or(m.author_nickname.clone(), |u| u.nickname.clone());
                messages =
                    messages.child(row().key(format!("msg-{}", m.id)).w_full().gap(12.0).child(pic).child(
                        col().grow(1.0).shrink().gap(3.0).child(text(name).font(theme::TITLE).color(p.text)).child(
                            text(m.body.clone()).font(theme::BODY).color(p.text).w_full().wrap().selectable(true),
                        ),
                    ));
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
    let composer = text_input(&s.draft, theme::BODY)
        .key("chat/composer")
        .label("Message")
        .placeholder(placeholder, p.faint)
        .color(p.text)
        .grow(1.0)
        .h(44.0)
        .padding(12.0)
        .radius(10.0)
        .fill(p.surface)
        .disabled(!online)
        .on_edit(|s: &mut State| &mut s.draft)
        .on_submit(|s: &mut State, _| s.send_draft());

    let mut body = col().key("chat").grow(1.0).shrink().h_full().fill(p.bg).child(header).child(separator(p));
    if let Some(notice) = &server.notice {
        body = body.child(text(notice.clone()).font(theme::LABEL).color(p.warn).px(16.0).py(6.0));
    }
    body.child(
        col()
            .key("chat/messages")
            .w_full()
            .grow(1.0)
            .shrink()
            .scroll(ScrollSpec { stick_bottom: true })
            .scroll_edge_fade(16.0)
            .child(messages),
    )
    .child(row().w_full().px(16.0).pb(16.0).child(composer))
}

// ---------------------------------------------------------------------------------------------
// Members

fn members(s: &State, server: &Server, p: &Palette) -> El {
    let mut list = col()
        .key("members")
        .w(232.0)
        .h_full()
        .fill(p.sidebar)
        .px(8.0)
        .py(8.0)
        .gap(1.0)
        .scroll(ScrollSpec::default())
        .child(section(&format!("Online — {}", server.users.len()), p));
    for u in &server.users {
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
            .child(user_picture(s, u, 32.0, speaking(s, server, u), p))
            .child(name);
        if let Some(badges) = voice_badges(u.voice, p) {
            r = r.child(badges);
        }
        list = list.child(r.on_secondary_press(on_user_menu(u.session)));
    }
    list.child(spacer())
}
