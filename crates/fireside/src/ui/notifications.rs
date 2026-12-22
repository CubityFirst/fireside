//! Notification settings: the server's tab, the bell over the chat, and muted channels in the
//! sidebar.

use fireside_core::notifications::{Level, Source};
use fireside_proto::{Channel, ChannelId, ChannelKind};
use rune::{El, Tx, col, el, icon, row, spacer, text};

use super::settings::card;
use super::widgets::{Kind, button, dropdown, field, icon_button, segment, segments, separator, toggle};
use crate::icons;
use crate::notify::{Change, level_label, summary};
use crate::slow_mode::now_ms;
use crate::state::{Server, State, Status};
use crate::theme::{self, Palette};
use crate::voice_chat;

/// The channel's notifications in the chat header: what applies on hover, and a menu to change it.
pub fn bell(s: &State, server: &Server, channel: ChannelId, p: &Palette) -> El {
    const KEY: &str = "chat/notifications";
    let now = now_ms();
    let e = s.notify_level(server, Some(channel), now);
    let (glyph, color) = match e.level {
        Level::Nothing => (&icons::BELL_OFF, p.danger),
        _ => (&icons::BELL, p.muted),
    };
    icon_button(KEY, glyph, &format!("Notifications: {}", summary(&e, now)), color, p)
        .on_press(move |s: &mut State, tx: &mut Tx| s.open_notify_menu(Some(channel), KEY.to_owned(), tx))
}

/// Whether nothing in `channel` alerts you, which the sidebar shows.
pub fn muted(s: &State, server: &Server, channel: ChannelId) -> bool {
    s.notify_level(server, Some(channel), now_ms()).level == Level::Nothing
}

/// Server settings → Notifications.
pub fn page(s: &State, server: &Server, p: &Palette) -> El {
    col().w_full().gap(16.0).child(whole_server(s, server, p)).child(channels(s, server, p))
}

fn hint(what: impl Into<String>, p: &Palette) -> El {
    text(what.into()).font(theme::LABEL).color(p.faint).w_full().wrap()
}

fn whole_server(s: &State, server: &Server, p: &Palette) -> El {
    let id = server.bookmark.id;
    let now = now_ms();
    let e = s.notify_level(server, None, now);
    let rule = s.notify_rule(server, None);
    let lasting = s.notify.rules.lasting(&server.bookmark, None).level;
    let quiet = e.level == Level::Nothing;

    let after = match (e.is_temporary(), e.until) {
        (true, Some(_)) => format!("Then back to: {}", level_label(lasting)),
        (true, None) => format!("Until you turn it back on. Then: {}", level_label(lasting)),
        (false, _) => "What channels here do unless they have their own setting".to_owned(),
    };
    let glyph = if quiet { &icons::BELL_OFF } else { &icons::BELL };
    let mut status = row()
        .key("notifications/status")
        .role("status")
        .label(format!("Right now: {}", summary(&e, now)))
        .w_full()
        .gap(14.0)
        .center_y()
        .child(el().size(40.0, 40.0).radius(20.0).fill(p.surface).center().child(icon(glyph, 22.0).color(if quiet {
            p.danger
        } else {
            p.text
        })))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(2.0)
                .child(text(summary(&e, now)).font(theme::TITLE).color(p.text).w_full().wrap())
                .child(hint(after, p)),
        );
    if e.is_temporary() {
        let label = if quiet { "Unmute" } else { "End now" };
        status = status.child(
            button("notifications/end", label, Kind::Primary, p)
                .on_press(move |s: &mut State| s.change_notify(id, None, Change::EndTemporary)),
        );
    }
    let levels = [Level::All, Level::Mentions, Level::Nothing].map(|level| {
        segment(format!("notifications/level-{level:?}"), level_label(level), lasting == level, p)
            .on_press(move |s: &mut State| s.change_notify(id, None, Change::Level(Some(level))))
    });
    const MENU: &str = "notifications/menu";
    let ignoring = rule.ignore_mass == Some(true);
    let flip = if ignoring { None } else { Some(true) };

    let mut page = card(p).child(status);
    if let Some(why) = held_back(s, server) {
        page = page.child(
            row()
                .key("notifications/held-back")
                .w_full()
                .gap(8.0)
                .center_y()
                .child(icon(&icons::INFO, 16.0).color(p.warn))
                .child(text(why).font(theme::LABEL).color(p.warn).grow(1.0).shrink().wrap()),
        );
    }
    page.child(separator(p))
        .child(field(
            "Notify me about",
            Some("Unread channels and mention counts still show, whatever you pick."),
            segments(levels.into(), p),
            p,
        ))
        .child(field(
            "For a while",
            Some(
                "Muting the server covers every channel, including those with their own setting. When the time is up, \
                 everything goes back to how it was.",
            ),
            button(MENU, "Mute for a while…", Kind::Secondary, p)
                .on_press(|s: &mut State, tx: &mut Tx| s.open_for_a_while_menu(MENU.to_owned(), tx)),
            p,
        ))
        .child(
            col()
                .w_full()
                .gap(2.0)
                .child(
                    toggle("notifications/ignore-mass", "Ignore @everyone and @here", ignoring, p)
                        .on_press(move |s: &mut State| s.change_notify(id, None, Change::IgnoreMass(flip))),
                )
                .child(hint(
                    "They count as ordinary messages, so they only notify you where that's All messages. One that \
                     also mentions you, or a role you have, still does.",
                    p,
                )),
        )
        .child(
            row().child(
                button("notifications/reset", "Reset to default", Kind::Secondary, p)
                    .disabled(rule.is_empty())
                    .on_press(move |s: &mut State| s.change_notify(id, None, Change::Reset)),
            ),
        )
}

/// Why nothing would reach you here whatever the levels say, if so.
fn held_back(s: &State, server: &Server) -> Option<&'static str> {
    let index = s.servers.iter().position(|sv| sv.bookmark.id == server.bookmark.id)?;
    if s.do_not_disturb(index) {
        Some("You're on Do Not Disturb, so nothing plays a sound or flashes.")
    } else if !s.settings.mention_sound && !s.settings.mention_flash {
        Some("Sounds and flashing are both off in User settings → Profile.")
    } else if s.settings.self_deaf {
        Some("You're deafened, so nothing plays a sound.")
    } else {
        None
    }
}

fn channels(s: &State, server: &Server, p: &Palette) -> El {
    let id = server.bookmark.id;
    let mut list = card(p).child(text("Channels").font(theme::TITLE).color(p.text));
    let sections = server.sections();
    let chats: Vec<&Channel> =
        sections.iter().flat_map(|c| c.channels.iter().copied()).filter(|c| server.has_chat(c)).collect();
    let online = server.status == Status::Online;
    if chats.is_empty() {
        let why = if online {
            "There are no channels with messages here that you can see."
        } else {
            "The channels you can see show here once you're connected."
        };
        list = list.child(hint(why, p));
    }
    if chats.iter().any(|c| c.kind == ChannelKind::Voice) {
        list = list.child(hint("In a voice channel this is about its chat. The call itself doesn't change.", p));
    }
    for c in chats {
        list = list.child(channel(s, server, c, p));
    }
    // Without a connection there's no telling which channels are gone.
    let unlisted = if online { s.notify_unlisted(server) } else { Vec::new() };
    if !unlisted.is_empty() {
        let what = match unlisted.len() {
            1 => "A channel that isn't listed has its own setting: it was deleted, or you can't see it now.".to_owned(),
            n => {
                format!("{n} channels that aren't listed have their own settings: deleted, or you can't see them now.")
            }
        };
        list = list.child(separator(p)).child(
            row().w_full().gap(12.0).center_y().child(hint(what, p).grow(1.0).shrink()).child(
                button("notifications/clear-unlisted", "Clear", Kind::Ghost, p).on_press(move |s: &mut State| {
                    s.clear_notify(id, &unlisted);
                }),
            ),
        );
    }
    list
}

/// A channel, what applies there and why, and a menu to change it.
fn channel(s: &State, server: &Server, c: &Channel, p: &Palette) -> El {
    let (server_id, id) = (server.bookmark.id, c.id);
    let now = now_ms();
    let e = s.notify_level(server, Some(id), now);
    let rule = s.notify_rule(server, Some(id));
    let menu = format!("notifications/channel-{id}");
    let glyph = match c.kind {
        ChannelKind::Text => &icons::HASH,
        ChannelKind::Voice => &icons::SPEAKER,
    };
    let mut line = row()
        .key(format!("notifications/row-{id}"))
        .w_full()
        .gap(10.0)
        .center_y()
        .child(icon(glyph, 18.0).color(p.faint))
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(1.0)
                .child(text(c.name.clone()).font(theme::BODY).color(p.text).single_line())
                .child(text(s.notify_why(server, id, &e, now)).font(theme::LABEL).color(p.faint).single_line()),
        );
    // Muted by the server isn't this channel's to undo: resetting it wouldn't change what shows.
    line = if rule.is_empty() {
        line.child(spacer().max_w(0.0))
    } else {
        let help = if e.source == Source::ServerTemporary {
            "Use the server's settings once it's unmuted"
        } else {
            "Use the server's settings"
        };
        line.child(
            icon_button(&format!("notifications/reset-{id}"), &icons::CLOSE, help, p.muted, p)
                .on_press(move |s: &mut State| s.change_notify(server_id, Some(id), Change::Reset)),
        )
    };
    line.child(
        el().w(230.0).child(
            dropdown(&menu, &summary(&e, now), p)
                .role("button")
                .label(format!("Notifications in {}: {}", voice_chat::label(c), summary(&e, now)))
                .on_press({
                    let menu = menu.clone();
                    move |s: &mut State, tx: &mut Tx| s.open_notify_menu(Some(id), menu.clone(), tx)
                }),
        ),
    )
}
