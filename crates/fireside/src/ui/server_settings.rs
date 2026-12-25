//! Per-server settings: overview, channels and roles for those allowed, notifications and local
//! options for everyone.

use fireside_proto::{ChannelKind, Permissions, ServerUpdateState, VoiceSettings};
use rune::{El, Tx, col, icon, row, text};

use super::settings::{card, layout, layout_docked, layout_width, nav_heading, nav_item};
use super::widgets::{Kind, button, field, icon_button, input, picture, segment, segments, step_button, stepper};
use crate::icons;
use crate::state::{Server, ServerForm, ServerTab, State};
use crate::theme::{self, Palette};

pub fn page(s: &State, tab: ServerTab, p: &Palette) -> El {
    let (Some(server), Some(form)) = (s.current(), s.server_form.as_ref()) else {
        return super::add::page(s, p);
    };
    let tab = server.shown_tab(tab);
    let mut nav = col().w_full().gap(2.0).child(nav_heading(&server.bookmark.name, p));
    let tabs = [
        (ServerTab::Overview, "Overview"),
        (ServerTab::Channels, "Channels"),
        (ServerTab::Emoji, "Emoji"),
        (ServerTab::Soundboard, "Soundboard"),
        (ServerTab::Integrations, "Webhooks and apps"),
        (ServerTab::Roles, "Roles"),
        (ServerTab::Members, "Members"),
        (ServerTab::Bans, "Bans"),
        (ServerTab::Audit, "Audit log"),
        (ServerTab::Automod, "AutoMod"),
        (ServerTab::Notifications, "Notifications"),
        (ServerTab::Local, "This device"),
    ];
    for (t, label) in tabs.into_iter().filter(|(t, _)| server.can_open_tab(*t)) {
        nav = nav.child(nav_item(format!("server-settings/tab-{label}"), label, t == tab, p).on_press(
            move |s: &mut State, tx: &mut Tx| {
                tx.instant();
                s.open_server_settings(t)
            },
        ));
    }
    let (title, content) = match tab {
        ServerTab::Overview if server.can(Permissions::ADMINISTRATOR) && server.supports(SERVER_UPDATE_SINCE) => {
            ("Overview", col().w_full().gap(16.0).child(overview(s, form, p)).child(server_update(server, p)))
        }
        ServerTab::Overview => ("Overview", overview(s, form, p)),
        ServerTab::Channels => ("Channels", channels(server, form, p)),
        ServerTab::Emoji => ("Emoji", super::custom_emoji::settings(s, p)),
        ServerTab::Soundboard => ("Soundboard", super::soundboard::settings(s, p)),
        ServerTab::Integrations => ("Webhooks and apps", super::integrations::settings(s, p)),
        ServerTab::Roles => {
            use super::roles;
            let bar = roles::save_bar(server, form, p);
            return layout_docked(nav, "Roles", roles::page(s, server, form, p), bar, roles::MAX_W, p);
        }
        ServerTab::Members => {
            // The members table gets the room it needs.
            return layout_width(nav, "Members", super::members::page(s, server, form, p), 1100.0, p);
        }
        ServerTab::Bans => ("Bans", super::bans::page(s, server, form, p)),
        ServerTab::Audit => ("Audit log", super::audit::page(s, server, p)),
        ServerTab::Automod => ("AutoMod", super::automod::page(server, form, p)),
        ServerTab::Notifications => ("Notifications", super::notifications::page(s, server, p)),
        ServerTab::Local => (
            "This device",
            col().w_full().gap(16.0).children(super::sign_in::account(s, server, p)).child(local(server, p)),
        ),
    };
    layout(nav, title, content, p)
}

fn overview(s: &State, form: &ServerForm, p: &Palette) -> El {
    let icon_row = row()
        .w_full()
        .gap(18.0)
        .center_y()
        .child(picture(s, form.icon, &form.name.text, &form.name.text, 80.0, false, p).radius(20.0))
        .child(
            col()
                .gap(8.0)
                .child(text("Server icon").font(theme::TITLE).color(p.text))
                .child(
                    text("Square images look best. PNG, JPEG, WebP or GIF, up to 512 KB.")
                        .font(theme::LABEL)
                        .color(p.faint),
                )
                .child(
                    row()
                        .gap(8.0)
                        .child(
                            button("server/icon-pick", "Upload image", Kind::Primary, p)
                                .on_press(|s: &mut State, tx: &mut Tx| s.pick_server_icon(tx)),
                        )
                        .child(
                            button("server/icon-clear", "Remove", Kind::Ghost, p)
                                .disabled(form.icon.is_none())
                                .on_press(|s: &mut State| s.clear_server_icon()),
                        ),
                ),
        );
    let name = input(&form.name, "server/name", "Server name", "Server name", p)
        .on_edit(|s: &mut State| &mut s.form_mut().name);
    let motd = input(&form.motd, "server/motd", "Message of the day", "Shown at the top of every channel", p)
        .on_edit(|s: &mut State| &mut s.form_mut().motd);
    let level = stepper(
        "server/min-level",
        format!("Level {}", form.min_level),
        step_button("server/min-level-down", "−", p).on_press(|s: &mut State| s.nudge_min_level(-1)),
        step_button("server/min-level-up", "+", p).on_press(|s: &mut State| s.nudge_min_level(1)),
        p,
    );
    card(p)
        .child(icon_row)
        .child(field("Server name", None, name, p))
        .child(field("Message of the day", None, motd, p))
        .child(field(
            "Minimum security level",
            Some("New connections below this are turned away. Higher levels make throwaway identities costly; 8 takes a moment, 24 takes minutes, 32 takes hours."),
            level,
            p,
        ))
        .child(row().child(button("server/save", "Save changes", Kind::Primary, p).on_press(|s: &mut State| s.save_server_overview())))
}

/// The protocol version servers can update themselves from. Older ones don't show the card.
const SERVER_UPDATE_SINCE: u32 = 21;

/// Updating the server itself, for administrators.
fn server_update(server: &Server, p: &Palette) -> El {
    let check = |label: &str| {
        button("server/update-check", label, Kind::Secondary, p).on_press(|s: &mut State| s.server_update(false))
    };
    let (status, action) = match &server.server_update {
        None => (String::new(), Some(check("Check for updates"))),
        Some(None) => ("Checking…".to_owned(), None),
        Some(Some(ServerUpdateState::UpToDate { current })) => {
            (format!("Up to date: this server runs v{current}, the newest release."), Some(check("Check again")))
        }
        Some(Some(ServerUpdateState::Available { current, latest })) => (
            format!("v{latest} is out. This server runs v{current}."),
            Some(
                button("server/update-install", &format!("Update to v{latest} and restart"), Kind::Primary, p)
                    .on_press(|s: &mut State| s.server_update(true)),
            ),
        ),
        Some(Some(ServerUpdateState::Installing { version })) => (format!("Installing v{version}…"), None),
        Some(Some(ServerUpdateState::Restarting { version })) => {
            (format!("Installed v{version}. The server is restarting."), None)
        }
        Some(Some(ServerUpdateState::Failed { message })) => {
            (format!("Couldn't update: {message}"), Some(check("Try again")))
        }
    };
    let mut body = col().w_full().gap(10.0);
    if !status.is_empty() {
        body = body.child(text(status).font(theme::BODY).color(p.text).w_full().wrap().selectable(true));
    }
    if let Some(action) = action {
        body = body.child(row().child(action));
    }
    card(p).key("server/update").child(field(
        "Server version",
        Some("Installs the newest Fireside server release from GitHub, and its browser client if this server hosts one. Restarting disconnects everyone for a moment."),
        body,
        p,
    ))
}

fn channels(server: &Server, form: &ServerForm, p: &Palette) -> El {
    let edit = server.can(Permissions::EDIT_CHANNELS);
    let delete = server.can(Permissions::DELETE_CHANNELS);
    let mut list = card(p).gap(6.0);
    for c in &server.channels {
        let id = c.id;
        let glyph = if c.kind == ChannelKind::Voice { &icons::SPEAKER } else { &icons::HASH };
        if form.editing_channel == Some(id) {
            list = list.child(channel_editor(c.kind, form, p));
            continue;
        }
        let detail = match c.kind {
            ChannelKind::Voice => format!("{} kbps", c.voice.bitrate / 1000),
            ChannelKind::Text => "Text".to_owned(),
        };
        let mut r = row()
            .key(format!("server/channel-{id}"))
            .w_full()
            .h(44.0)
            .px(10.0)
            .gap(10.0)
            .center_y()
            .radius(8.0)
            .hover_fill(p.hover)
            .child(icon(glyph, 18.0).color(p.faint))
            .child(text(c.name.clone()).font(theme::BODY).color(p.text).single_line().grow(1.0).shrink())
            .child(text(detail).font(theme::LABEL).color(p.faint).single_line());
        if edit {
            r = r.child(
                icon_button(&format!("server/channel-{id}/edit"), &icons::EDIT, "Edit channel", p.muted, p)
                    .on_press(move |s: &mut State| s.edit_channel(id)),
            );
        }
        if delete {
            r = r.child(
                icon_button(&format!("server/channel-{id}/delete"), &icons::TRASH, "Delete channel", p.danger, p)
                    .on_press(move |s: &mut State| s.delete_channel(id)),
            );
        }
        list = list.child(r);
    }
    if !server.can(Permissions::CREATE_CHANNELS) {
        return list;
    }

    let kind = form.new_channel_kind;
    let create = card(p).child(field(
        "New channel",
        None,
        col()
            .w_full()
            .gap(10.0)
            .child(row().child(segments(
                vec![
                        segment("server/new-voice".into(), "Voice", kind == ChannelKind::Voice, p)
                            .on_press(|s: &mut State| s.form_mut().new_channel_kind = ChannelKind::Voice),
                        segment("server/new-text".into(), "Text", kind == ChannelKind::Text, p)
                            .on_press(|s: &mut State| s.form_mut().new_channel_kind = ChannelKind::Text),
                    ],
                p,
            )))
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .child(
                        input(&form.new_channel, "server/new-name", "Channel name", "Channel name", p)
                            .grow(1.0)
                            .on_edit(|s: &mut State| &mut s.form_mut().new_channel)
                            .on_submit(|s: &mut State, _| s.create_channel()),
                    )
                    .child(
                        button("server/create", "Create", Kind::Primary, p)
                            .h(40.0)
                            .on_press(|s: &mut State| s.create_channel()),
                    ),
            ),
        p,
    ));
    col().w_full().gap(16.0).child(list).child(create)
}

/// Inline editor for one channel: name, and for voice channels bitrate.
fn channel_editor(kind: ChannelKind, form: &ServerForm, p: &Palette) -> El {
    let v = form.channel_voice;
    let mut editor =
        col().key("server/channel-editor").w_full().padding(14.0).gap(14.0).radius(10.0).fill(p.surface).child(field(
            "Name",
            None,
            input(&form.channel_name, "server/channel-name", "Channel name", "Channel name", p)
                .on_edit(|s: &mut State| &mut s.form_mut().channel_name)
                .on_submit(|s: &mut State, _| s.save_channel()),
            p,
        ));
    if kind == ChannelKind::Voice {
        let rates = VoiceSettings::BITRATE_CHOICES
            .iter()
            .map(|&kbps| {
                segment(format!("server/bitrate-{kbps}"), &format!("{kbps}"), v.bitrate == kbps * 1000, p)
                    .on_press(move |s: &mut State| s.set_channel_voice(VoiceSettings::new(kbps * 1000)))
            })
            .collect();
        editor = editor.child(field("Bitrate (kbps)", Some(&VoiceSettings::bitrate_hint()), segments(rates, p), p));
    }
    editor.child(
        row()
            .gap(8.0)
            .child(button("server/channel-save", "Save", Kind::Primary, p).on_press(|s: &mut State| s.save_channel()))
            .child(
                button("server/channel-cancel", "Cancel", Kind::Ghost, p)
                    .on_press(|s: &mut State| s.cancel_channel_edit()),
            ),
    )
}

fn local(server: &Server, p: &Palette) -> El {
    let fp = server.bookmark.fingerprint.clone().unwrap_or_else(|| "not learned yet".into());
    card(p)
        .child(field(
            "Address",
            None,
            text(server.bookmark.address.clone()).font(theme::BODY).color(p.text).selectable(true),
            p,
        ))
        .child(field(
            "Certificate fingerprint",
            Some("Fireside checks this on every connection, so nobody can pretend to be this server."),
            text(fp).font(theme::MONO).color(p.muted).w_full().wrap().selectable(true),
            p,
        ))
        .child(
            row()
                .gap(8.0)
                .child(
                    button("server/reconnect", "Reconnect", Kind::Secondary, p)
                        .on_press(|s: &mut State| s.reconnect_current()),
                )
                .child(button("server/leave", "Leave server", Kind::Danger, p).on_press(|s: &mut State| {
                    if let Some(id) = s.current().map(|sv| sv.bookmark.id) {
                        s.ask_leave(id);
                    }
                })),
        )
}
