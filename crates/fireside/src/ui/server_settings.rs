//! Per-server settings: overview and channels for admins, local options for everyone.

use fireside_proto::{ChannelKind, VoiceCodec, VoiceSettings};
use rune::{El, Tx, col, icon, row, text};

use super::settings::{card, layout, nav_heading, nav_item};
use super::widgets::{Kind, button, field, icon_button, input, picture, segment, segments, step_button, stepper};
use crate::icons;
use crate::state::{Server, ServerForm, ServerTab, State};
use crate::theme::{self, Palette};

/// Bitrate presets offered for voice channels, in kbps.
pub(super) const BITRATES: [u32; 8] = [16, 24, 32, 48, 64, 96, 128, 192];

pub fn page(s: &State, tab: ServerTab, p: &Palette) -> El {
    let (Some(server), Some(form)) = (s.current(), s.server_form.as_ref()) else {
        return super::add::page(s, p);
    };
    let admin = server.is_admin();
    let mut nav = col().w_full().gap(2.0).child(nav_heading(&server.bookmark.name, p));
    let mut tabs = vec![(ServerTab::Local, "This device")];
    if admin {
        tabs.insert(0, (ServerTab::Overview, "Overview"));
        tabs.insert(1, (ServerTab::Channels, "Channels"));
        tabs.insert(2, (ServerTab::Emoji, "Emoji"));
    }
    for (t, label) in tabs {
        nav = nav.child(nav_item(format!("server-settings/tab-{label}"), label, t == tab, p).on_press(
            move |s: &mut State, tx: &mut Tx| {
                tx.instant();
                s.open_server_settings(t)
            },
        ));
    }
    let (title, content) = match tab {
        ServerTab::Overview if admin => ("Overview", overview(s, form, p)),
        ServerTab::Channels if admin => ("Channels", channels(server, form, p)),
        ServerTab::Emoji if admin => ("Emoji", super::custom_emoji::settings(s, p)),
        _ => ("This device", local(server, p)),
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

fn channels(server: &Server, form: &ServerForm, p: &Palette) -> El {
    let mut list = card(p).gap(6.0);
    for c in &server.channels {
        let id = c.id;
        let glyph = if c.kind == ChannelKind::Voice { &icons::SPEAKER } else { &icons::HASH };
        if form.editing_channel == Some(id) {
            list = list.child(channel_editor(c.kind, form, p));
            continue;
        }
        let detail = match c.kind {
            ChannelKind::Voice => format!("{} · {} kbps", c.voice.codec.label(), c.voice.bitrate / 1000),
            ChannelKind::Text => "Text".to_owned(),
        };
        list = list.child(
            row()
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
                .child(text(detail).font(theme::LABEL).color(p.faint).single_line())
                .child(
                    icon_button(&format!("server/channel-{id}/edit"), &icons::EDIT, "Edit channel", p.muted, p)
                        .on_press(move |s: &mut State| s.edit_channel(id)),
                )
                .child(
                    icon_button(&format!("server/channel-{id}/delete"), &icons::TRASH, "Delete channel", p.danger, p)
                        .on_press(move |s: &mut State| s.delete_channel(id)),
                ),
        );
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

/// Inline editor for one channel: name, and for voice channels codec and bitrate.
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
        let codecs = VoiceCodec::ALL
            .iter()
            .map(|&codec| {
                segment(format!("server/codec-{codec:?}"), codec.label(), v.codec == codec, p)
                    .on_press(move |s: &mut State| s.set_channel_voice(VoiceSettings { codec, ..v }))
            })
            .collect();
        let rates = BITRATES
            .iter()
            .map(|&kbps| {
                segment(format!("server/bitrate-{kbps}"), &format!("{kbps}"), v.bitrate == kbps * 1000, p)
                    .on_press(move |s: &mut State| s.set_channel_voice(VoiceSettings { bitrate: kbps * 1000, ..v }))
            })
            .collect();
        editor = editor
            .child(field(
                "Codec",
                Some(
                    "Opus Voice is tuned for speech. Opus Music keeps the full frequency range, for music and streams.",
                ),
                segments(codecs, p),
                p,
            ))
            .child(field(
                "Bitrate (kbps)",
                Some(
                    "Higher sounds better and uses more bandwidth for everyone in the channel. 64 is plenty for voice.",
                ),
                segments(rates, p),
                p,
            ));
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
                .child(
                    button("server/leave", "Leave server", Kind::Danger, p)
                        .on_press(|s: &mut State| s.remove_current()),
                ),
        )
}
