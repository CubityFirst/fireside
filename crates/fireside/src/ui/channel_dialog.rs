//! The dialog behind the sidebar's right-click menus: edit a channel, create a channel or
//! category, rename a category, confirm deleting a channel.

use fireside_proto::{ChannelKind, MAX_TOPIC_CHARS, VoiceCodec, VoiceSettings, slow_mode};
use rune::{Color, El, TextEdit, Tx, col, el, row, spacer, text};

use super::widgets::{Kind, button, dropdown, field, input, segment, segments};
use crate::channel_admin::DialogKind;
use crate::state::State;
use crate::theme::{self, Palette};

/// The dialog over everything else, or `None` when it's closed (or its server isn't shown).
pub fn overlay(s: &State, p: &Palette) -> Option<El> {
    let (server, kind) = s.channel_dialog.open?;
    let current = s.current().filter(|sv| sv.bookmark.id == server)?;
    let d = &s.channel_dialog;
    let channel = match kind {
        DialogKind::EditChannel(id) | DialogKind::DeleteChannel(id) => Some(current.channel(id)?),
        _ => None,
    };

    let (title, action, danger) = match kind {
        DialogKind::EditChannel(_) => ("Edit channel".to_owned(), "Save", false),
        DialogKind::NewChannel(_) => ("Create channel".to_owned(), "Create", false),
        DialogKind::NewCategory => ("Create category".to_owned(), "Create", false),
        DialogKind::RenameCategory(_) => ("Rename category".to_owned(), "Save", false),
        DialogKind::DeleteChannel(_) => {
            let name = channel.map_or(String::new(), |c| c.name.clone());
            (format!("Delete {}?", name), "Delete channel", true)
        }
    };

    let mut body = col().w_full().gap(16.0);
    match kind {
        DialogKind::DeleteChannel(_) => {
            let what = match channel.map(|c| c.kind) {
                Some(ChannelKind::Text) => "Its messages are deleted for everyone. This can't be undone.",
                _ => "Anyone in it is moved out of voice. This can't be undone.",
            };
            body = body.child(text(what).font(theme::BODY).color(p.muted).w_full().wrap());
        }
        DialogKind::NewCategory | DialogKind::RenameCategory(_) => {
            body = body.child(name_field(&d.name, "Category name", p));
        }
        DialogKind::NewChannel(_) => {
            let k = d.kind;
            let kinds = vec![
                segment("dialog/kind-text".into(), "Text", k == ChannelKind::Text, p)
                    .on_press(|s: &mut State| s.channel_dialog.kind = ChannelKind::Text),
                segment("dialog/kind-voice".into(), "Voice", k == ChannelKind::Voice, p)
                    .on_press(|s: &mut State| s.channel_dialog.kind = ChannelKind::Voice),
            ];
            body = body.child(field("Type", None, segments(kinds, p), p)).child(name_field(&d.name, "Channel name", p));
        }
        DialogKind::EditChannel(_) => {
            body = body.child(name_field(&d.name, "Channel name", p));
            match channel.map(|c| c.kind) {
                Some(ChannelKind::Text) => {
                    let topic = input(&d.topic, "dialog/topic", "Topic", "What this channel is for", p)
                        .on_edit(|s: &mut State| &mut s.channel_dialog.topic)
                        .on_submit(|s: &mut State, _| s.submit_channel_dialog());
                    let hint = format!("Shown at the top of the channel. Up to {MAX_TOPIC_CHARS} characters.");
                    body =
                        body.child(field("Topic", Some(&hint), topic, p)).child(slow_mode_field(d.slow_mode_secs, p));
                }
                _ => body = body.child(voice_fields(d.voice, p)),
            }
        }
    }

    let mut buttons = row().w_full().gap(8.0).center_y();
    if let DialogKind::EditChannel(id) = kind {
        buttons = buttons.child(
            button("dialog/delete", "Delete", Kind::Ghost, p)
                .on_press(move |s: &mut State| s.open_channel_dialog(DialogKind::DeleteChannel(id))),
        );
    }
    buttons = buttons
        .child(spacer())
        .child(button("dialog/cancel", "Cancel", Kind::Ghost, p).on_press(|s: &mut State| s.close_channel_dialog()))
        .child(
            button("dialog/submit", action, if danger { Kind::Danger } else { Kind::Primary }, p)
                .on_press(|s: &mut State| s.submit_channel_dialog()),
        );

    let card = col()
        .key("channel-dialog")
        .role("dialog")
        .label(title.clone())
        .modal_tx(true, |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.close_channel_dialog()
        })
        .w(460.0)
        .padding(22.0)
        .gap(20.0)
        .radius(12.0)
        .fill(p.surface)
        .border(1.0, p.separator)
        .shadow(8.0, 28.0, Color::BLACK.alpha(0.35))
        .child(text(title).font(theme::HEADING).color(p.text))
        .child(body)
        .child(buttons);
    Some(
        el().key("channel-dialog/scrim")
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(Color::BLACK.alpha(0.5))
            .center()
            .child(card),
    )
}

fn name_field(edit: &TextEdit, title: &str, p: &Palette) -> El {
    let name = input(edit, "dialog/name", title, title, p)
        .on_edit(|s: &mut State| &mut s.channel_dialog.name)
        .on_submit(|s: &mut State, _| s.submit_channel_dialog());
    field(title, None, name, p)
}

fn slow_mode_field(secs: u32, p: &Palette) -> El {
    let hint = match secs {
        0 => "Members can post as often as they like.".to_owned(),
        _ => format!("Members wait {} between messages. Admins are exempt.", slow_mode::describe(secs)),
    };
    let menu = dropdown(crate::slow_mode::DIALOG_MENU, &slow_mode::label(secs), p)
        .on_press(|s: &mut State, tx: &mut Tx| s.slow_mode_menu(tx));
    field("Slow mode", Some(&hint), menu, p)
}

fn voice_fields(v: VoiceSettings, p: &Palette) -> El {
    let codecs = VoiceCodec::ALL
        .iter()
        .map(|&codec| {
            segment(format!("dialog/codec-{codec:?}"), codec.label(), v.codec == codec, p)
                .on_press(move |s: &mut State| s.set_dialog_voice(VoiceSettings { codec, ..v }.snapped()))
        })
        .collect();
    let rates = VoiceSettings::bitrate_choices(v.codec)
        .iter()
        .map(|&kbps| {
            segment(format!("dialog/bitrate-{kbps}"), &format!("{kbps}"), v.bitrate == kbps * 1000, p)
                .on_press(move |s: &mut State| s.set_dialog_voice(VoiceSettings { bitrate: kbps * 1000, ..v }))
        })
        .collect();
    col()
        .w_full()
        .gap(16.0)
        .child(field(
            "Codec",
            Some("Opus Voice is tuned for speech. Opus Music keeps the full range, in stereo."),
            segments(codecs, p),
            p,
        ))
        .child(field(
            "Bitrate (kbps)",
            Some("Higher sounds better and uses more bandwidth for everyone in the channel."),
            segments(rates, p),
            p,
        ))
}
