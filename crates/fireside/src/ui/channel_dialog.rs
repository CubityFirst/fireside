//! The dialog behind the sidebar's right-click menus: edit a channel, create a channel or
//! category, rename a category, confirm deleting a channel, a role or a message, prune
//! members, and a channel's permission overrides (see [`super::channel_perms`]).

use fireside_proto::{ChannelKind, MAX_TOPIC_CHARS, Permissions, VoiceSettings, slow_mode};
use rune::{Color, El, TextEdit, Tx, col, el, row, spacer, text};

use super::integrations;
use super::widgets::{Kind, button, dropdown, field, input, segment, segments, toggle, user_picture};
use crate::channel_admin::DialogKind;
use crate::state::{PruneOptions, State};
use crate::theme::{self, Palette};
use crate::voice_chat;

/// The dialog over everything else, or `None` when it's closed (or its server isn't shown).
pub fn overlay(s: &State, window_h: f32, p: &Palette) -> Option<El> {
    let (server, kind) = s.channel_dialog.open?;
    let current = s.current().filter(|sv| sv.bookmark.id == server)?;
    let d = &s.channel_dialog;
    let channel = match kind {
        DialogKind::EditChannel(id) | DialogKind::DeleteChannel(id) | DialogKind::ChannelPermissions(id) => {
            Some(current.channel(id)?)
        }
        _ => None,
    };
    let role = match kind {
        DialogKind::DeleteRole(id) => Some(current.role(id)?),
        _ => None,
    };
    let message = match kind {
        DialogKind::DeleteMessage(c, m) => Some(current.message(c, m)?),
        _ => None,
    };
    let new_owner = match kind {
        DialogKind::TransferOwnership => Some(current.new_owner(&d.new_owner)?),
        _ => None,
    };
    let edit_channels = current.can(Permissions::EDIT_CHANNELS);
    let set_topics = current.can(Permissions::SET_TOPICS);

    let prune_count = s.prune_count();
    let prune_action = match prune_count {
        Some(n) => format!("Prune {n} {}", if n == 1 { "member" } else { "members" }),
        None => "Prune members".to_owned(),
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
        DialogKind::DeleteRole(_) => {
            let name = role.map_or(String::new(), |r| r.name.clone());
            (format!("Delete the {name} role?"), "Delete role", true)
        }
        DialogKind::DeleteMessage(..) => ("Delete message?".to_owned(), "Delete", true),
        DialogKind::Prune => ("Prune members".to_owned(), prune_action.as_str(), true),
        DialogKind::ChannelPermissions(_) => {
            let name = channel.map_or(String::new(), voice_chat::name);
            (format!("Permissions for {name}"), "Done", false)
        }
        DialogKind::TransferOwnership => ("Transfer ownership?".to_owned(), "Transfer ownership", true),
    };

    let mut body = col().w_full().gap(16.0);
    match kind {
        DialogKind::DeleteChannel(_) => {
            let what = match channel.map(|c| c.kind) {
                Some(ChannelKind::Text) => "Its messages are deleted for everyone. This can't be undone.",
                Some(_) if channel.is_some_and(|c| current.has_chat(c)) => {
                    "Anyone in it is moved out of voice, and its chat is deleted for everyone. This can't be undone."
                }
                _ => "Anyone in it is moved out of voice. This can't be undone.",
            };
            body = body.child(text(what).font(theme::BODY).color(p.muted).w_full().wrap());
        }
        DialogKind::DeleteRole(_) => {
            let what = "Everyone who has it loses its permissions and colour. This can't be undone.";
            body = body.child(text(what).font(theme::BODY).color(p.muted).w_full().wrap());
        }
        DialogKind::DeleteMessage(..) => {
            let m = message?;
            let mine = current.is_my_uid(&m.author_uid);
            let what = if mine {
                "It's removed for everyone. This can't be undone."
            } else {
                "It's removed for everyone, including its author. This can't be undone."
            };
            // The message as it shows in chat, so it's clear which one goes.
            let author = current.users.iter().find(|u| u.uid == m.author_uid);
            let pic = match author {
                Some(u) => user_picture(s, u, 32.0, false, p),
                None => integrations::author_picture(s, current, &m.author_uid, &m.author_nickname, 32.0, p),
            };
            let name = author.map_or(m.author_nickname.clone(), |u| u.nickname.clone());
            let color = author.and_then(|u| current.user_color(u)).unwrap_or(p.text);
            let preview = row()
                .key("dialog/message-preview")
                .w_full()
                .padding(12.0)
                .gap(12.0)
                .radius(10.0)
                .fill(p.bg)
                .border(1.0, p.separator)
                .child(pic)
                .child(
                    col()
                        .grow(1.0)
                        .shrink()
                        .gap(3.0)
                        .child(integrations::badged(
                            text(name).font(theme::TITLE).color(color).single_line(),
                            &m.author_uid,
                            p,
                        ))
                        .child(
                            text(clip(&fireside_proto::emoji::untag(&m.body, super::custom_emoji::current(s)), 280))
                                .font(theme::BODY)
                                .color(p.text)
                                .w_full()
                                .wrap(),
                        ),
                );
            body = body
                .child(text(what).font(theme::BODY).color(p.muted).w_full().wrap())
                .child(preview)
                .child(text("Tip: hold Shift to skip this.").font(theme::LABEL).color(p.faint));
        }
        DialogKind::TransferOwnership => body = body.child(super::owner::transfer(s, new_owner?, p)),
        DialogKind::Prune => body = body.child(prune_fields(d.prune, prune_count, p)),
        DialogKind::ChannelPermissions(_) => {
            // Under the title, over the button, and clear of the window's edges.
            let room = (window_h - 200.0).max(160.0);
            body = body.child(super::channel_perms::body(s, current, channel?, room, p));
        }
        DialogKind::NewCategory | DialogKind::RenameCategory(_) => {
            body = body.child(name_field(&d.name, "Category name", true, p));
        }
        DialogKind::NewChannel(_) => {
            let k = d.kind;
            let kinds = vec![
                segment("dialog/kind-text".into(), "Text", k == ChannelKind::Text, p)
                    .on_press(|s: &mut State| s.channel_dialog.kind = ChannelKind::Text),
                segment("dialog/kind-voice".into(), "Voice", k == ChannelKind::Voice, p)
                    .on_press(|s: &mut State| s.channel_dialog.kind = ChannelKind::Voice),
            ];
            body = body.child(field("Type", None, segments(kinds, p), p)).child(name_field(
                &d.name,
                "Channel name",
                true,
                p,
            ));
        }
        DialogKind::EditChannel(_) => {
            body = body.child(name_field(&d.name, "Channel name", edit_channels, p));
            match channel.map(|c| c.kind) {
                Some(ChannelKind::Text) => {
                    let mut topic = input(&d.topic, "dialog/topic", "Topic", "What this channel is for", p);
                    topic = if set_topics {
                        topic
                            .on_edit(|s: &mut State| &mut s.channel_dialog.topic)
                            .on_submit(|s: &mut State, _| s.submit_channel_dialog())
                    } else {
                        topic.disabled(true)
                    };
                    let hint = if set_topics {
                        format!("Shown at the top of the channel. Up to {MAX_TOPIC_CHARS} characters.")
                    } else {
                        "Changing the topic needs the Set topics permission.".to_owned()
                    };
                    let topic = field("Topic", Some(&hint), topic, p);
                    body = body.child(if set_topics { topic } else { topic.dim(0.5) }).child(slow_mode_field(
                        d.slow_mode_secs,
                        edit_channels,
                        p,
                    ));
                }
                _ => {
                    body = body.child(voice_fields(d.voice, edit_channels, p));
                    if channel.is_some_and(|c| current.has_chat(c)) {
                        body = body.child(slow_mode_field(d.slow_mode_secs, edit_channels, p));
                    }
                }
            }
        }
    }

    let mut buttons = row().w_full().gap(8.0).center_y();
    if let DialogKind::EditChannel(id) = kind
        && current.can(Permissions::DELETE_CHANNELS)
    {
        buttons = buttons.child(
            button("dialog/delete", "Delete", Kind::Ghost, p)
                .on_press(move |s: &mut State| s.open_channel_dialog(DialogKind::DeleteChannel(id))),
        );
    }
    let done_only = matches!(kind, DialogKind::ChannelPermissions(_));
    let mut submit = button("dialog/submit", action, if danger { Kind::Danger } else { Kind::Primary }, p)
        .on_press(|s: &mut State| s.submit_channel_dialog());
    // Prune waits for a count, and has nothing to do at zero.
    if kind == DialogKind::Prune && prune_count.is_none_or(|n| n == 0) {
        submit = submit.disabled(true).dim(0.5);
    }
    buttons = buttons.child(spacer());
    if !done_only {
        buttons = buttons.child(
            button("dialog/cancel", "Cancel", Kind::Ghost, p).on_press(|s: &mut State| s.close_channel_dialog()),
        );
    }
    buttons = buttons.child(submit);

    let card = col()
        .key("channel-dialog")
        .role("dialog")
        .label(title.clone())
        .modal_tx(true, |s: &mut State, tx: &mut Tx| {
            tx.instant();
            s.close_channel_dialog()
        })
        .w(if done_only { 640.0 } else { 460.0 })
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

/// Days unseen offered for pruning.
const PRUNE_DAYS: [u32; 5] = [7, 30, 90, 180, 365];

/// The prune dialog's options, what pruning means, and the live count for these options.
fn prune_fields(o: PruneOptions, count: Option<u32>, p: &Palette) -> El {
    let days = PRUNE_DAYS
        .iter()
        .map(|&days| {
            segment(format!("dialog/prune-{days}"), &days.to_string(), o.days == days, p)
                .on_press(move |s: &mut State| s.set_prune_options(PruneOptions { days, ..o }))
        })
        .collect();
    let roles = toggle("dialog/prune-roles", "Include members with roles", o.include_roles, p)
        .checked(o.include_roles)
        .on_press(move |s: &mut State| s.set_prune_options(PruneOptions { include_roles: !o.include_roles, ..o }));
    let explain = "Removes offline members ranked below you. Banned identities stay banned. Anyone pruned \
        can rejoin with an invite, as a new member. Their messages stay.";
    let (count_text, color) = match count {
        Some(0) => ("Nobody would be removed.".to_owned(), p.muted),
        Some(n) => (format!("{n} {} would be removed.", if n == 1 { "member" } else { "members" }), p.text),
        None => ("Counting…".to_owned(), p.faint),
    };
    let unseen = if o.days == 1 { "1 day".to_owned() } else { format!("{} days", o.days) };
    col()
        .w_full()
        .gap(16.0)
        .child(text(explain).font(theme::BODY).color(p.muted).w_full().wrap())
        .child(field("Not seen for (days)", None, segments(days, p), p))
        .child(roles)
        .child(
            col()
                .key("dialog/prune-count")
                .w_full()
                .padding(12.0)
                .gap(3.0)
                .radius(10.0)
                .fill(p.bg)
                .border(1.0, p.separator)
                .child(text(count_text).font(theme::TITLE).color(color))
                .child(
                    text(format!(
                        "Offline for over {unseen}{}.",
                        if o.include_roles { ", roles or not" } else { ", with no roles" }
                    ))
                    .font(theme::LABEL)
                    .color(p.faint),
                ),
        )
}

/// A name field. When it isn't `editable` (no permission) it's greyed out and unfocusable.
fn name_field(edit: &TextEdit, title: &str, editable: bool, p: &Palette) -> El {
    let name = input(edit, "dialog/name", title, title, p);
    if !editable {
        return field(title, Some("Renaming needs the Edit channels permission."), name.disabled(true), p).dim(0.5);
    }
    let name = name
        .on_edit(|s: &mut State| &mut s.channel_dialog.name)
        .on_submit(|s: &mut State, _| s.submit_channel_dialog());
    field(title, None, name, p)
}

/// Read-only without `EDIT_CHANNELS`.
fn slow_mode_field(secs: u32, enabled: bool, p: &Palette) -> El {
    let hint = match secs {
        0 => "Members can post as often as they like.".to_owned(),
        _ => format!(
            "Members wait {} between messages. People with Bypass slow mode are exempt.",
            slow_mode::describe(secs)
        ),
    };
    let menu = dropdown(crate::slow_mode::DIALOG_MENU, &slow_mode::label(secs), p);
    let menu =
        if enabled { menu.on_press(|s: &mut State, tx: &mut Tx| s.slow_mode_menu(tx)) } else { menu.disabled(true) };
    let field = field("Slow mode", Some(&hint), menu, p);
    if enabled { field } else { field.dim(0.5) }
}

/// Bitrate picker; the codec follows from it. Read-only without `EDIT_CHANNELS`.
fn voice_fields(v: VoiceSettings, enabled: bool, p: &Palette) -> El {
    let rates = VoiceSettings::BITRATE_CHOICES
        .iter()
        .map(|&kbps| {
            let seg = segment(format!("dialog/bitrate-{kbps}"), &format!("{kbps}"), v.bitrate == kbps * 1000, p);
            if !enabled {
                return seg.disabled(true);
            }
            seg.on_press(move |s: &mut State| s.set_dialog_voice(VoiceSettings::new(kbps * 1000)))
        })
        .collect();
    let fields = col().w_full().gap(16.0).child(field(
        "Bitrate (kbps)",
        Some(&VoiceSettings::bitrate_hint()),
        segments(rates, p),
        p,
    ));
    if enabled { fields } else { fields.dim(0.5) }
}

/// `body` cut to `max` characters, with an ellipsis if anything was cut.
fn clip(body: &str, max: usize) -> String {
    match body.char_indices().nth(max) {
        Some((at, _)) => format!("{}…", body[..at].trim_end()),
        None => body.to_owned(),
    }
}
