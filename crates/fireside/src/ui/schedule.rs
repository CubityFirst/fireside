//! Scheduled messages in the chat: the clock button by the composer, its "Send later" menu, and
//! the list of what's waiting in this channel above the message box.

use fireside_proto::ScheduledText;
use jiff::Zoned;
use rune::{Align, Color, Cx, El, ScrollSpec, Side, Tx, col, el, icon, row, spacer, text};

use super::widgets::{self, Kind};
use crate::icons;
use crate::schedule::{self, CUSTOM_FIELD, Custom};
use crate::state::{Server, State, Status};
use crate::theme::{self, Palette};

const BUTTON: &str = "send-later/button";
const WIDTH: f32 = 320.0;
/// Longest preview of a scheduled message in the list, in characters.
const PREVIEW_CHARS: usize = 140;

/// The clock beside the emoji button.
pub fn button(s: &State, enabled: bool, p: &Palette) -> El {
    let open = s.send_later_menu().is_some();
    let b = el()
        .key(BUTTON)
        .role("button")
        .label("Send later")
        .help("Send later")
        .size(38.0, 34.0)
        .center()
        .radius(8.0)
        .fill(if open { p.selected } else { Color::TRANSPARENT })
        .hover_fill(p.hover)
        .layer_opacity(if enabled { 1.0 } else { 0.4 })
        .child(icon(&icons::CLOCK, 22.0).color(if open { p.text } else { p.muted }));
    if enabled { b.on_press(|s: &mut State, tx: &mut Tx| s.toggle_send_later(tx)) } else { b }
}

/// The open menu, and a transparent layer behind it that closes it on an outside press.
pub fn menu(s: &State, p: &Palette) -> Vec<El> {
    let Some(menu) = s.send_later_menu() else { return Vec::new() };
    let now = schedule::now();
    let ready = !s.draft.text.trim().is_empty() && s.can_schedule();

    let mut panel = col()
        .key("send-later")
        .w(WIDTH)
        .radius(12.0)
        .fill(p.sidebar)
        .border(1.0, p.separator)
        .clip_rounded(12.0)
        .on_escape(|s: &mut State, tx: &mut Tx| s.close_send_later(tx))
        .child(
            col()
                .w_full()
                .px(14.0)
                .pt(12.0)
                .pb(6.0)
                .gap(2.0)
                .child(text("Send later").font(theme::TITLE).color(p.text))
                .child(
                    text(if ready {
                        "The server posts it for you, even if you're offline then."
                    } else {
                        "Write your message first, then pick when it goes out."
                    })
                    .font(theme::LABEL)
                    .color(p.faint)
                    .w_full()
                    .wrap(),
                ),
        );

    let mut presets = col().w_full().px(6.0).pb(6.0);
    for (i, preset) in schedule::presets(&now).into_iter().enumerate() {
        let at = preset.at.timestamp().as_second();
        let aside = if preset.at.date() == now.date() {
            preset.at.strftime("%H:%M").to_string()
        } else {
            preset.at.strftime("%a %H:%M").to_string()
        };
        let mut r = row()
            .key(format!("send-later/preset-{i}"))
            .role("button")
            .label(format!("{}, {}", preset.label, schedule::describe(&preset.at, &now)))
            .w_full()
            .h(36.0)
            .px(10.0)
            .gap(8.0)
            .center_y()
            .radius(6.0)
            .layer_opacity(if ready { 1.0 } else { 0.4 })
            .child(text(preset.label).font(theme::BODY).color(p.text).single_line())
            .child(spacer())
            .child(text(aside).font(theme::LABEL).color(p.faint).single_line());
        if ready {
            r = r.hover_fill(p.hover).on_press(move |s: &mut State, tx: &mut Tx| s.schedule_draft(at, tx));
        }
        presets = presets.child(r);
    }
    panel = panel.child(presets).child(widgets::separator(p));

    let verdict = schedule::custom(&menu.custom.text, &now);
    let (hint, hint_color) = match &verdict {
        Custom::Empty => ("Times are in your time zone.".to_owned(), p.faint),
        Custom::Unreadable => ("Try 18:30, tomorrow 9am, fri 5pm, 24 dec or in 2h.".to_owned(), p.warn),
        Custom::Past => ("That time has already passed.".to_owned(), p.warn),
        Custom::TooFar => ("That's more than 30 days away.".to_owned(), p.warn),
        Custom::At(at) => (format!("Sends {}.", schedule::describe(at, &now)), p.muted),
    };
    let field = widgets::input(&menu.custom, CUSTOM_FIELD, "Custom time", "Pick a time, e.g. fri 17:30", p)
        .single_line()
        .on_edit(|s: &mut State| &mut s.schedule.menu.as_mut().expect("menu open").custom)
        .on_submit(|s: &mut State, tx: &mut Tx| s.schedule_custom(tx));
    let can_custom = ready && matches!(verdict, Custom::At(_));
    let mut schedule_button = widgets::button("send-later/schedule", "Schedule", Kind::Primary, p)
        .layer_opacity(if can_custom { 1.0 } else { 0.5 });
    if can_custom {
        schedule_button = schedule_button.on_press(|s: &mut State, tx: &mut Tx| s.schedule_custom(tx));
    }
    panel = panel.child(
        col()
            .w_full()
            .padding(12.0)
            .gap(8.0)
            .child(text("CUSTOM TIME").font(theme::SECTION).color(p.muted))
            .child(field)
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .center_y()
                    .child(
                        text(hint.clone())
                            .key("send-later/hint")
                            .role("status")
                            .label(hint)
                            .font(theme::LABEL)
                            .color(hint_color)
                            .grow(1.0)
                            .shrink()
                            .wrap(),
                    )
                    .child(schedule_button),
            ),
    );

    let panel = panel.anchored(BUTTON, Side::Top, Align::End, 8.0);
    let scrim = el()
        .key("send-later/scrim")
        .size(8000.0, 8000.0)
        .anchored_backdrop(BUTTON)
        .on_press(|s: &mut State, tx: &mut Tx| s.close_send_later(tx));
    vec![scrim, panel]
}

/// Above the message box: how many messages you have waiting in this channel, opening into the
/// list with Edit and Cancel on each.
pub fn list(s: &State, server: &Server, p: &Palette) -> Option<El> {
    let channel = server.text_channel?;
    if server.status != Status::Online {
        return None;
    }
    let waiting = server.scheduled_in(channel);
    let next = waiting.iter().find(|m| m.failed.is_none());
    let failed = waiting.iter().filter(|m| m.failed.is_some()).count();
    if waiting.is_empty() {
        return None;
    }
    let now = schedule::now();
    let open = s.schedule.list_open;

    let count = waiting.len();
    let mut summary = format!("{count} scheduled {}", if count == 1 { "message" } else { "messages" });
    if let Some(next) = next {
        summary.push_str(&format!(" \u{b7} next {}", schedule::describe(&schedule::local(next.send_at), &now)));
    }
    let mut header = row()
        .key("chat/scheduled/header")
        .role("button")
        .label(format!("{summary}. {}", if open { "Hide the list" } else { "Show the list" }))
        .w_full()
        .h(34.0)
        .px(12.0)
        .gap(8.0)
        .center_y()
        .hover_fill(p.hover)
        .on_press(|s: &mut State, _: &mut Tx| s.toggle_scheduled_list())
        .child(icon(&icons::CLOCK, 16.0).color(p.muted))
        .child(text(summary).font(theme::LABEL).color(p.muted).single_line().shrink());
    if failed > 0 {
        header =
            header.child(text(format!("\u{b7} {failed} not sent")).font(theme::LABEL).color(p.danger).single_line());
    }
    header = header
        .child(spacer())
        .child(text(if open { "Hide" } else { "Show" }).font(theme::LABEL).color(p.faint).single_line())
        .child(el().child(icon(&icons::CHEVRON_DOWN, 16.0).color(p.faint)).rotate(if open {
            std::f32::consts::PI
        } else {
            0.0
        }));

    let mut card = col().key("chat/scheduled").w_full().radius(10.0).fill(p.surface).clip_rounded(10.0).child(header);
    if open {
        // About five rows, then it scrolls, so a long list can't push the composer away.
        let mut rows = col().w_full().max_h(240.0).scroll(ScrollSpec::default()).px(4.0).pb(4.0).gap(2.0);
        for m in &waiting {
            rows = rows.child(entry(m, &server.links().readable(&m.body), &now, p));
        }
        card = card.child(widgets::separator(p)).child(rows);
    }
    Some(el().w_full().px(16.0).pb(8.0).child(card))
}

/// One scheduled message: when (or why it didn't go), the start of its `body`, Edit and Cancel.
fn entry(m: &ScheduledText, body: &str, now: &Zoned, p: &Palette) -> El {
    let id = m.id;
    let (when, color) = match m.failed {
        Some(why) => (format!("Not sent: {why}"), p.danger),
        None => (schedule::describe_capitalized(&schedule::local(m.send_at), now), p.muted),
    };
    let first_line = body.lines().next().unwrap_or_default();
    let mut preview: String = first_line.chars().take(PREVIEW_CHARS).collect();
    if preview.len() < body.trim_end().len() {
        preview.push('\u{2026}');
    }
    let edit = widgets::icon_button(
        &format!("chat/scheduled/{id}/edit"),
        &icons::EDIT,
        "Edit (moves it back into the message box)",
        p.muted,
        p,
    )
    .size(28.0, 28.0)
    .on_press(move |s: &mut State, tx: &mut Tx| s.edit_scheduled(id, tx));
    let (glyph, help) = if m.failed.is_some() { (&icons::CLOSE, "Dismiss") } else { (&icons::TRASH, "Cancel it") };
    let cancel = widgets::icon_button(&format!("chat/scheduled/{id}/cancel"), glyph, help, p.muted, p)
        .size(28.0, 28.0)
        .on_press(move |s: &mut State, _: &mut Tx| s.cancel_scheduled(id));
    row()
        .key(format!("chat/scheduled/{id}"))
        .w_full()
        .px(8.0)
        .py(4.0)
        .gap(10.0)
        .center_y()
        .radius(6.0)
        .hover_fill(p.hover)
        .child(
            col()
                .grow(1.0)
                .shrink()
                .gap(1.0)
                .child(text(when).font(theme::LABEL).color(color).single_line())
                .child(text(preview).font(theme::BODY).color(p.text).single_line()),
        )
        .child(edit)
        .child(cancel)
}

/// Rebuilds the view on the minute while times are shown, so "in 30 minutes" and "today" stay
/// right.
pub fn wake(s: &State, cx: &mut Cx<State>) {
    let showing = s.send_later_menu().is_some()
        || s.current().is_some_and(|server| server.text_channel.is_some_and(|c| !server.scheduled_in(c).is_empty()));
    if showing {
        let now = crate::slow_mode::now_ms();
        cx.wake_at_unix(now - now.rem_euclid(60_000) + 60_000);
    }
}
