//! The window: server rail | channel sidebar | chat | member list.

use fireside_core::UpdateEvent;
use fireside_core::update::CURRENT_VERSION;
use fireside_proto::{ChannelKind, UserInfo};
use rune::{Cx, El, ScrollSpec, Tx, col, el, row, spacer, text, text_input};

use crate::state::{Server, State, Status};
use crate::theme::{self, Palette, palette};

pub fn view(s: &State, _cx: &mut Cx<State>) -> El {
    let p = palette();
    let main = match s.current() {
        Some(server) => chat(s, server, &p),
        None => add_server(s, &p),
    };
    let mut root = row().w_full().h_full().fill(p.bg).child(rail(s, &p)).child(sidebar(s, &p)).child(main);
    if let Some(server) = s.current().filter(|sv| sv.status == Status::Online) {
        root = root.child(members(server, &p));
    }
    root
}

fn initials(name: &str) -> String {
    let mut out: String = name.split_whitespace().filter_map(|w| w.chars().next()).take(2).collect();
    if out.is_empty() {
        out = name.chars().take(1).collect();
    }
    out.to_uppercase()
}

fn status_color(status: &Status, p: &Palette) -> rune::Color {
    match status {
        Status::Online => p.live,
        Status::Connecting => p.warn,
        Status::Offline => p.faint,
        Status::Failed(_) => p.danger,
    }
}

// ---------------------------------------------------------------------------------------------
// Server rail

fn rail(s: &State, p: &Palette) -> El {
    let mut rail = col().key("rail").w(72.0).h_full().pt(12.0).gap(8.0).items_center().fill(p.rail);
    for (i, server) in s.servers.iter().enumerate() {
        let selected = s.selected == Some(i) && !s.adding;
        let icon = el()
            .key(format!("rail/server-{}", server.bookmark.id))
            .role("button")
            .label(server.bookmark.name.clone())
            .size(48.0, 48.0)
            .radius(if selected { 16.0 } else { 24.0 })
            .center()
            .fill(if selected { p.accent } else { p.surface })
            .hover_fill(if selected { p.accent } else { p.selected })
            .child(text(initials(&server.bookmark.name)).font(theme::TITLE).color(if selected {
                p.on_accent
            } else {
                p.text
            }))
            .child(el().size(12.0, 12.0).radius(6.0).fill(status_color(&server.status, p)).absolute(38.0, 38.0))
            .on_press(move |s: &mut State| s.select(i));
        rail = rail.child(icon);
    }
    if !s.servers.is_empty() {
        rail = rail.child(el().w(32.0).h(2.0).radius(1.0).fill(p.separator));
    }
    rail.child(
        el().key("rail/add")
            .role("button")
            .label("Add a server")
            .size(48.0, 48.0)
            .radius(24.0)
            .center()
            .fill(if s.adding { p.live } else { p.surface })
            .hover_fill(p.selected)
            .child(text("+").font(theme::HERO).color(if s.adding { p.on_accent } else { p.live }))
            .on_press(|s: &mut State| s.open_add()),
    )
    .child(spacer())
    .child(version_button(s, p))
}

/// Bottom of the rail: the running version; press to check for updates.
fn version_button(s: &State, p: &Palette) -> El {
    let (label, color) = match &s.update {
        Some(UpdateEvent::Checking) => ("Checking…".to_owned(), p.muted),
        Some(UpdateEvent::UpToDate) => ("Latest".to_owned(), p.live),
        Some(UpdateEvent::Available { .. } | UpdateEvent::Installed { .. }) => ("Update".to_owned(), p.accent),
        _ => (format!("v{CURRENT_VERSION}"), p.faint),
    };
    el().key("rail/version")
        .role("button")
        .label(format!("Fireside {CURRENT_VERSION}. Check for updates"))
        .help("Check for updates")
        .w(64.0)
        .h(28.0)
        .mb(10.0)
        .center()
        .radius(6.0)
        .hover_fill(p.hover)
        .child(text(label).font(theme::SECTION).color(color).single_line())
        .on_press(|s: &mut State| s.check_for_update())
}

/// Shown at the top of the sidebar while an update needs attention.
fn update_banner(s: &State, p: &Palette) -> Option<El> {
    let banner = |title: String| {
        col()
            .key("update")
            .w_full()
            .padding(12.0)
            .gap(8.0)
            .fill(p.surface)
            .child(text(title).font(theme::LABEL).color(p.text).w_full().wrap())
    };
    let el = match s.update.as_ref()? {
        UpdateEvent::Available { version, page_url } => {
            let url = page_url.clone();
            banner(format!("Fireside {version} is available")).child(
                row()
                    .gap(6.0)
                    .child(
                        button("update/install", "Update", p.accent, p.on_accent, p)
                            .on_press(|s: &mut State| s.install_update()),
                    )
                    .child(button("update/notes", "What's new", p.bg, p.muted, p).on_press(
                        move |_: &mut State, tx: &mut Tx| {
                            if let Err(e) = tx.open_url(&url) {
                                tracing::warn!("couldn't open release notes: {e:?}");
                            }
                        },
                    )),
            )
        }
        UpdateEvent::Installing { version } => banner(format!("Downloading Fireside {version}…")),
        UpdateEvent::Installed { version } => banner(format!("Fireside {version} is installed. Restart to use it."))
            .child(
                button("update/restart", "Restart now", p.accent, p.on_accent, p)
                    .on_press(|s: &mut State| s.restart_for_update()),
            ),
        UpdateEvent::Failed(reason) => banner(format!("Update check failed: {reason}"))
            .child(button("update/dismiss", "Dismiss", p.bg, p.muted, p).on_press(|s: &mut State| s.update = None)),
        UpdateEvent::Checking | UpdateEvent::UpToDate => return None,
    };
    Some(el)
}

// ---------------------------------------------------------------------------------------------
// Channel sidebar

fn sidebar(s: &State, p: &Palette) -> El {
    let mut side = col().key("sidebar").w(240.0).h_full().fill(p.sidebar);
    let title = s.current().map_or("Fireside".to_owned(), |sv| sv.bookmark.name.clone());
    side = side.child(
        row().h(52.0).w_full().px(16.0).center_y().child(text(title).font(theme::TITLE).color(p.text).single_line()),
    );
    side = side.child(el().w_full().h(1.0).fill(p.separator));
    if let Some(banner) = update_banner(s, p) {
        side = side.child(banner).child(el().w_full().h(1.0).fill(p.separator));
    }

    let mut list = col().key("channels").w_full().grow(1.0).shrink().py(8.0).px(8.0).gap(2.0);
    match s.current() {
        Some(server) if server.status == Status::Online => list = channel_list(list, server, p),
        Some(server) => {
            let msg = match &server.status {
                Status::Connecting => "Connecting…".to_owned(),
                Status::Failed(reason) => format!("Couldn't connect: {reason}"),
                _ => "Offline".to_owned(),
            };
            list = list.child(text(msg).font(theme::BODY).color(p.muted).w_full().wrap().padding(8.0));
            if !matches!(server.status, Status::Connecting) {
                list = list.child(button("sidebar/reconnect", "Reconnect", p.surface, p.text, p).on_press(
                    |s: &mut State| {
                        if let Some(i) = s.selected {
                            s.connect(i);
                        }
                    },
                ));
            }
        }
        None => {
            list = list.child(
                text("Servers you add show up on the left. Each one is run by someone in your community, not by us.")
                    .font(theme::BODY)
                    .color(p.muted)
                    .w_full()
                    .wrap()
                    .padding(8.0),
            );
        }
    }
    side.child(list).child(user_panel(s, p))
}

fn section(label: &str, p: &Palette) -> El {
    text(label.to_uppercase()).font(theme::SECTION).color(p.faint).pt(12.0).pb(4.0).px(8.0)
}

fn channel_list(mut list: El, server: &Server, p: &Palette) -> El {
    let my_voice = server.my_voice_channel();
    list = list.child(section("Text channels", p));
    for c in server.channels.iter().filter(|c| c.kind == ChannelKind::Text) {
        let selected = server.text_channel == Some(c.id);
        let id = c.id;
        list = list.child(
            row()
                .key(format!("channel-{id}"))
                .role("button")
                .label(format!("{} text channel", c.name))
                .w_full()
                .h(32.0)
                .px(8.0)
                .gap(6.0)
                .center_y()
                .radius(6.0)
                .fill(if selected { p.selected } else { rune::Color::TRANSPARENT })
                .hover_fill(if selected { p.selected } else { p.hover })
                .child(text("#").font(theme::TITLE).color(p.faint))
                .child(
                    text(c.name.clone()).font(theme::BODY).color(if selected { p.text } else { p.muted }).single_line(),
                )
                .on_press(move |s: &mut State| s.select_text_channel(id)),
        );
    }
    list = list.child(section("Voice channels", p));
    for c in server.channels.iter().filter(|c| c.kind == ChannelKind::Voice) {
        let here = my_voice == Some(c.id);
        let id = c.id;
        list = list.child(
            row()
                .key(format!("channel-{id}"))
                .role("button")
                .label(format!("{} voice channel", c.name))
                .help(if here { "Leave voice" } else { "Join voice" })
                .w_full()
                .h(32.0)
                .px(8.0)
                .gap(6.0)
                .center_y()
                .radius(6.0)
                .hover_fill(p.hover)
                .child(text("◖").font(theme::LABEL).color(if here { p.live } else { p.faint }))
                .child(text(c.name.clone()).font(theme::BODY).color(if here { p.text } else { p.muted }).single_line())
                .on_press(move |s: &mut State| s.toggle_voice(id)),
        );
        for u in server.users.iter().filter(|u| u.voice_channel == Some(c.id)) {
            list = list.child(
                row()
                    .key(format!("voice-user-{}", u.session))
                    .w_full()
                    .h(26.0)
                    .pl(30.0)
                    .gap(8.0)
                    .center_y()
                    .child(avatar(u, 18.0, p))
                    .child(text(u.nickname.clone()).font(theme::LABEL).color(p.muted).single_line()),
            );
        }
    }
    list
}

fn user_panel(s: &State, p: &Palette) -> El {
    let mut panel = col().key("me").w_full().padding(10.0).gap(8.0).fill(p.rail);
    if let Some(server) = s.current()
        && let Some(channel) = server.my_voice_channel().and_then(|id| server.channel(id))
    {
        panel = panel.child(
            row()
                .w_full()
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
                .child(
                    button("me/leave-voice", "Leave", p.surface, p.danger, p).on_press(|s: &mut State| s.leave_voice()),
                ),
        );
        panel = panel.child(el().w_full().h(1.0).fill(p.separator));
    }
    let improve_label = if s.improving { "Working…" } else { "Improve" };
    panel.child(
        row()
            .w_full()
            .gap(10.0)
            .center_y()
            .child(
                el().size(32.0, 32.0)
                    .radius(16.0)
                    .center()
                    .fill(p.accent)
                    .child(text(initials(&s.me.nickname)).font(theme::LABEL).color(p.on_accent)),
            )
            .child(
                col()
                    .grow(1.0)
                    .shrink()
                    .child(text(s.me.nickname.clone()).font(theme::TITLE).color(p.text).single_line())
                    .child(
                        text(format!("lvl {} · {}", s.me.security_level, &s.me.uid[..6.min(s.me.uid.len())]))
                            .font(theme::MONO)
                            .color(p.faint)
                            .single_line(),
                    ),
            )
            .child(
                button("me/improve", improve_label, p.surface, p.muted, p)
                    .help("Raise your identity's security level. Some servers require a minimum.")
                    .disabled(s.improving)
                    .on_press(|s: &mut State| s.improve_identity()),
            ),
    )
}

// ---------------------------------------------------------------------------------------------
// Chat

fn chat(s: &State, server: &Server, p: &Palette) -> El {
    let channel = server.text_channel.and_then(|id| server.channel(id));
    let title = channel.map_or("No channel".to_owned(), |c| format!("# {}", c.name));
    let motd = server.info.as_ref().map(|i| i.motd.clone()).unwrap_or_default();

    let header = row()
        .key("chat/header")
        .h(52.0)
        .w_full()
        .px(16.0)
        .gap(12.0)
        .center_y()
        .child(text(title).font(theme::TITLE).color(p.text))
        .child(text(motd).font(theme::BODY).color(p.faint).single_line().grow(1.0).shrink())
        .child(
            button("chat/remove", "Remove server", p.surface, p.muted, p).on_press(|s: &mut State| s.remove_current()),
        );

    let mut messages = col().w_full().gap(14.0).px(16.0).py(16.0);
    let list = channel.and_then(|c| server.messages.get(&c.id));
    match list {
        Some(list) if !list.is_empty() => {
            for m in list {
                messages = messages.child(
                    row()
                        .key(format!("msg-{}", m.id))
                        .w_full()
                        .gap(12.0)
                        .child(avatar_named(&m.author_nickname, 36.0, p))
                        .child(
                            col()
                                .grow(1.0)
                                .shrink()
                                .gap(2.0)
                                .child(text(m.author_nickname.clone()).font(theme::TITLE).color(p.text))
                                .child(
                                    text(m.body.clone())
                                        .font(theme::BODY)
                                        .color(p.text)
                                        .w_full()
                                        .wrap()
                                        .selectable(true),
                                ),
                        ),
                );
            }
        }
        Some(_) => {
            messages = messages.child(text("No messages yet. Say hello.").font(theme::BODY).color(p.faint));
        }
        None if server.status == Status::Online => {
            messages = messages.child(text("Loading…").font(theme::BODY).color(p.faint));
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

    let mut body = col()
        .key("chat")
        .grow(1.0)
        .shrink()
        .h_full()
        .fill(p.bg)
        .child(header)
        .child(el().w_full().h(1.0).fill(p.separator));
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
// Member list

fn members(server: &Server, p: &Palette) -> El {
    let mut list = col()
        .key("members")
        .w(220.0)
        .h_full()
        .fill(p.sidebar)
        .px(8.0)
        .py(12.0)
        .gap(2.0)
        .child(section(&format!("Online — {}", server.users.len()), p));
    for u in &server.users {
        let mut name = row()
            .gap(6.0)
            .center_y()
            .grow(1.0)
            .shrink()
            .child(text(u.nickname.clone()).font(theme::BODY).color(p.text).single_line());
        if u.groups.iter().any(|g| g == "admin") {
            name = name.child(text("admin").font(theme::LABEL).color(p.accent));
        }
        list = list.child(
            row()
                .key(format!("member-{}", u.session))
                .w_full()
                .h(40.0)
                .px(8.0)
                .gap(10.0)
                .center_y()
                .radius(6.0)
                .hover_fill(p.hover)
                .help(format!("UID {}", u.uid))
                .child(avatar(u, 28.0, p))
                .child(name),
        );
    }
    list
}

// ---------------------------------------------------------------------------------------------
// Add server

fn add_server(s: &State, p: &Palette) -> El {
    let field = text_input(&s.add_input, theme::BODY)
        .key("add/input")
        .label("Server address or invite link")
        .placeholder("fireside://host:7710?fp=…   or   host:port", p.faint)
        .color(p.text)
        .grow(1.0)
        .h(44.0)
        .padding(12.0)
        .radius(10.0)
        .fill(p.surface)
        .on_edit(|s: &mut State| &mut s.add_input)
        .on_submit(|s: &mut State, _| s.submit_add());
    let connect = button("add/connect", "Join", p.accent, p.on_accent, p)
        .h(44.0)
        .px(20.0)
        .on_press(|s: &mut State| s.submit_add());

    let mut card = col().key("add").w(520.0).gap(14.0).padding(28.0).radius(16.0).fill(p.sidebar)
        .child(text("Join a fireside").font(theme::HERO).color(p.text))
        .child(
            text("Paste an invite link from whoever runs the server. Links include the server's certificate fingerprint, so you know you're talking to the right machine. A bare address works too; Fireside will remember the certificate it sees first.")
                .font(theme::BODY)
                .color(p.muted)
                .w_full()
                .wrap(),
        )
        .child(row().w_full().gap(8.0).child(field).child(connect));
    if let Some(err) = &s.add_error {
        card = card.child(text(err.clone()).font(theme::LABEL).color(p.danger).w_full().wrap());
    }
    card = card.child(el().w_full().h(1.0).fill(p.separator)).child(
        text(format!(
            "You're {} with identity {}… (security level {}). Your identity lives on this device; servers know you by it, not by an account.",
            s.me.nickname,
            &s.me.uid[..8.min(s.me.uid.len())],
            s.me.security_level
        ))
        .font(theme::LABEL)
        .color(p.faint)
        .w_full()
        .wrap(),
    );
    col().key("add/page").grow(1.0).shrink().h_full().center().fill(p.bg).child(card)
}

// ---------------------------------------------------------------------------------------------
// Pieces

fn button(key: &str, label: &str, fill: rune::Color, color: rune::Color, p: &Palette) -> El {
    el().key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .h(30.0)
        .px(12.0)
        .center()
        .radius(8.0)
        .fill(fill)
        .hover_fill(p.selected)
        .child(text(label.to_owned()).font(theme::LABEL).color(color))
}

/// Deterministic colour per UID so people are recognisable before avatars exist.
fn avatar(u: &UserInfo, size: f32, p: &Palette) -> El {
    avatar_with(&u.nickname, &u.uid, size, p)
}

fn avatar_named(nickname: &str, size: f32, p: &Palette) -> El {
    avatar_with(nickname, nickname, size, p)
}

fn avatar_with(nickname: &str, seed: &str, size: f32, p: &Palette) -> El {
    let hue = seed.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32)) % 360;
    el().size(size, size).radius(size / 2.0).center().fill(rune::oklch(0.62, 0.11, hue as f32)).child(
        text(initials(nickname)).font(if size >= 28.0 { theme::LABEL } else { theme::SECTION }).color(p.on_accent),
    )
}
