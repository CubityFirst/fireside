//! Pinned messages: the pin in the channel header, and the panel of the channel's pins it opens,
//! each with Jump and (if you may) Unpin.

use fireside_proto::{MAX_PINS, TextMessage};
use rune::{Align, Color, El, ScrollSpec, Side, Tx, col, el, icon, row, spacer, text};

use super::widgets::{self, Kind, icon_button, user_picture};
use super::{attachments, emoji, integrations, markdown, names};
use crate::attach::Item;
use crate::icons;
use crate::pins::BUTTON;
use crate::schedule;
use crate::state::{Server, State};
use crate::theme::{self, Palette};
use crate::voice_chat;

const WIDTH: f32 = 440.0;
const LIST_MAX_H: f32 = 480.0;

/// The pin at the right of the channel header, lit while the panel is open. `None` on a server
/// from before pins.
pub fn button(s: &State, server: &Server, p: &Palette) -> Option<El> {
    if !server.has_pins() || server.text_channel.is_none() {
        return None;
    }
    let open = s.pins_panel().is_some();
    let b = icon_button(BUTTON, &icons::PIN, "Pinned messages", if open { p.text } else { p.muted }, p)
        .fill(if open { p.selected } else { Color::TRANSPARENT })
        .on_press(|s: &mut State, _: &mut Tx| s.toggle_pins());
    Some(b)
}

/// The open panel, hanging from the header's pin in a chat `room` wide, and a transparent layer
/// behind it that closes it on an outside press.
pub fn panel(s: &State, server: &Server, room: f32, p: &Palette) -> Vec<El> {
    let Some(channel) = s.pins_panel() else { return Vec::new() };
    let name = server.channel(channel).map_or(String::new(), voice_chat::name);
    let pins = server.pins.get(&channel);
    let can_pin = server.can_pin(channel);

    let mut heading =
        col().w_full().px(14.0).pt(12.0).pb(10.0).gap(2.0).child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(icon(&icons::PIN, 18.0).color(p.muted))
                .child(text("Pinned messages").font(theme::TITLE).color(p.text).single_line())
                .child(spacer())
                .children(pins.filter(|l| !l.is_empty()).map(|l| {
                    text(format!("{} of {MAX_PINS}", l.len())).font(theme::LABEL).color(p.faint).single_line()
                })),
        );
    if !name.is_empty() {
        heading = heading.child(text(format!("in {name}")).font(theme::LABEL).color(p.faint).single_line());
    }

    let body = match pins {
        None => text("Loading…").font(theme::BODY).color(p.faint).px(14.0).pb(14.0),
        Some(list) if list.is_empty() => empty(can_pin, p),
        Some(list) => {
            let nicknames: Vec<&str> = server.users.iter().map(|u| u.nickname.as_str()).collect();
            let now = schedule::now();
            let mut cards = col().w_full().gap(8.0);
            for m in list {
                cards = cards.child(card(s, server, m, &nicknames, can_pin, &now, p));
            }
            col()
                .key("chat/pins/list")
                .w_full()
                .max_h(LIST_MAX_H)
                .scroll(ScrollSpec::default())
                .scroll_edge_fade(12.0)
                .px(10.0)
                .pb(10.0)
                .child(cards)
        }
    };

    let panel = col()
        .key("chat/pins")
        .role("dialog")
        .label(format!("Pinned messages in {name}"))
        .w(WIDTH.min(room - 16.0))
        .radius(12.0)
        .fill(p.sidebar)
        .border(1.0, p.separator)
        .shadow(4.0, 16.0, Color::BLACK.alpha(0.35))
        .clip_rounded(12.0)
        .on_escape(|s: &mut State, _: &mut Tx| s.close_pins())
        .child(heading)
        .child(body)
        .anchored(BUTTON, Side::Bottom, Align::End, 8.0);
    let scrim = el()
        .key("chat/pins/scrim")
        .size(8000.0, 8000.0)
        .anchored_backdrop(BUTTON)
        .on_press(|s: &mut State, _: &mut Tx| s.close_pins());
    vec![scrim, panel]
}

/// No pins yet: what they're for, and how to add one if you may.
fn empty(can_pin: bool, p: &Palette) -> El {
    let how = if can_pin {
        "Pin a message from the pin on its hover bar, or right-click it, to keep it here."
    } else {
        "Messages pinned here stay easy to find, however far back they are."
    };
    col()
        .key("chat/pins/empty")
        .w_full()
        .px(24.0)
        .pt(12.0)
        .pb(24.0)
        .gap(6.0)
        .items_center()
        .child(
            el().size(48.0, 48.0).radius(24.0).fill(p.surface).center().child(icon(&icons::PIN, 24.0).color(p.faint)),
        )
        .child(text("No pinned messages yet").font(theme::TITLE).color(p.text).pt(6.0))
        .child(text(how).font(theme::LABEL).color(p.faint).w_full().wrap().align(Align::Center))
}

/// One pinned message: who wrote it and when, its text, and who pinned it.
fn card(
    s: &State,
    server: &Server,
    m: &TextMessage,
    nicknames: &[&str],
    can_pin: bool,
    now: &jiff::Zoned,
    p: &Palette,
) -> El {
    let (channel, id) = (m.channel, m.id);
    let author = server.user_by_uid(&m.author_uid);
    let pic = match author {
        Some(u) => user_picture(s, u, 28.0, false, p),
        None => integrations::author_picture(s, server, &m.author_uid, &m.author_nickname, 28.0, p),
    };
    let name = author.map_or(m.author_nickname.clone(), |u| u.nickname.clone());
    let color = author.and_then(|u| server.name_color(&u.roles));
    let sent = schedule::describe_capitalized(&schedule::local(m.sent_at), now);

    let mut top = row()
        .w_full()
        .gap(8.0)
        .center_y()
        .child(pic)
        .child(
            col()
                .grow(1.0)
                .shrink()
                .child(integrations::badged(
                    names::colored(text(name.clone()).font(theme::TITLE), color, p.text).single_line(),
                    &m.author_uid,
                    p,
                ))
                .child(text(sent).font(theme::LABEL).color(p.faint).single_line()),
        )
        .child(
            widgets::button(&format!("chat/pins/{id}/jump"), "Jump", Kind::Secondary, p)
                .h(28.0)
                .px(10.0)
                .label(format!("Jump to {name}'s message"))
                .on_press(move |s: &mut State, tx: &mut Tx| s.jump_to_pin(channel, id, tx)),
        );
    if can_pin {
        top = top.child(
            icon_button(&format!("chat/pins/{id}/unpin"), &icons::CLOSE, "Unpin message", p.muted, p)
                .size(28.0, 28.0)
                .on_press(move |s: &mut State, _: &mut Tx| s.set_pinned(channel, id, false)),
        );
    }

    let is_custom = |e| super::custom_emoji::by_id(super::custom_emoji::of(s, server.bookmark.id), e).is_some();
    let edited = m.edited_at.is_some();
    let text_el = match emoji::emoji_only_count(&m.body, is_custom) {
        Some(1..=3) if edited => {
            col().child(markdown::jumbo(s, server.bookmark.id, &m.body)).child(markdown::edited_mark(p))
        }
        Some(1..=3) => markdown::jumbo(s, server.bookmark.id, &m.body),
        _ => {
            let chips = super::server::chips(server, nicknames, m);
            markdown::message(s, (server.bookmark.id, id), &m.body, &chips, edited, p)
        }
    };

    let mut card = col()
        .key(format!("chat/pins/{id}"))
        .w_full()
        .padding(10.0)
        .gap(6.0)
        .radius(8.0)
        .fill(p.bg)
        .border(1.0, p.separator)
        .child(top);
    if !m.body.is_empty() || m.attachments.is_empty() {
        card = card.child(text_el);
    }
    let files = Item::of_channel(server.bookmark.id, m);
    if let Some(files) = attachments::under_message(s, &format!("chat/pins/{id}"), files, p) {
        card = card.child(files);
    }
    if let Some(pin) = &m.pinned {
        let by = server.user_by_uid(&pin.by_uid).map_or(pin.by_nickname.as_str(), |u| u.nickname.as_str());
        let when = schedule::describe(&schedule::local(pin.at), now);
        card =
            card.child(text(format!("Pinned by {by} \u{b7} {when}")).font(theme::LABEL).color(p.faint).single_line());
    }
    card
}
