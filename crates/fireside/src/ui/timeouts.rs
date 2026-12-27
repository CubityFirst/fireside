//! Timeouts on screen: how long, in the dialog; what you see while you're in one yourself; and
//! who else is, for people who may time others out. Reasons are drawn as they were typed: no
//! markup, links or pings.

use fireside_proto::bans::MAX_REASON_CHARS;
use rune::{El, col, icon, row, text};

use super::widgets::{field, input, segment, segments};
use crate::icons;
use crate::state::{Server, State};
use crate::theme::{self, Palette};
use crate::timeouts::{AMOUNT, Held, PRESETS, Unit};

/// "For how long", in the dialog.
pub fn length_field(s: &State, p: &Palette) -> El {
    let length = &s.moderation_length;
    let mut presets: Vec<El> = PRESETS
        .into_iter()
        .map(|(secs, label)| {
            segment(format!("moderation/for-{secs}"), label, length.preset == Some(secs), p)
                .on_press(move |s: &mut State| s.moderation_length.preset = Some(secs))
        })
        .collect();
    presets.push(segment("moderation/for-other".into(), "Other", length.preset.is_none(), p).on_press(
        |s: &mut State, tx: &mut rune::Tx| {
            s.moderation_length.preset = None;
            tx.focus_when_shown(AMOUNT, true);
        },
    ));
    let mut control = col().w_full().gap(8.0).child(row().child(segments(presets, p)));
    if length.preset.is_none() {
        let units = Unit::ALL.into_iter().map(|unit| {
            segment(format!("moderation/unit-{unit:?}"), unit.label(), length.unit == unit, p)
                .on_press(move |s: &mut State| s.moderation_length.unit = unit)
        });
        let amount = input(&length.amount, AMOUNT, "How long", "2", p)
            .w(84.0)
            .max_len(8)
            .on_edit(|s: &mut State| &mut s.moderation_length.amount);
        control = control.child(row().w_full().gap(8.0).center_y().child(amount).child(segments(units.collect(), p)));
        if let Err(why) = length.secs() {
            control = control.child(text(why).key("moderation/length").role("status").font(theme::LABEL).color(p.warn));
        }
    }
    field("For how long", None, control, p)
}

/// What the dialog says about the timeout they're already in.
pub fn already(held: &Held, p: &Palette) -> El {
    col()
        .key("moderation/already")
        .w_full()
        .padding(12.0)
        .gap(4.0)
        .radius(8.0)
        .fill(p.chrome)
        .child(text(format!("Timed out for another {}", held.left())).font(theme::BODY_STRONG).color(p.text))
        .children(about(held, p))
}

/// Why, how long in all, and by whom.
fn about(held: &Held, p: &Palette) -> [El; 2] {
    let t = &held.timeout;
    let why = match fireside_proto::bans::given(&t.reason) {
        Some(reason) => text(reason.to_owned()).color(p.text),
        None => text("No reason given").color(p.faint),
    };
    let by = t.by.as_ref().map_or("the server's host", |by| by.nickname.as_str());
    let how = format!("{} in all, by {by}", fireside_proto::timeouts::in_words(t.secs));
    [why.font(theme::LABEL).w_full().wrap(), text(how).font(theme::LABEL).color(p.faint).w_full().wrap()]
}

/// On the card of someone who's timed out.
pub fn on_card(held: &Held, p: &Palette) -> El {
    col()
        .key("profile-card/timed-out")
        .w_full()
        .gap(6.0)
        .child(text("TIMED OUT").font(theme::SECTION).color(p.muted))
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(icon(&icons::CLOCK, 16.0).color(p.warn))
                .child(text(format!("Another {}", held.left())).font(theme::LABEL).color(p.text).single_line()),
        )
        .children(about(held, p))
}

/// A clock beside someone's name, if you may know they're timed out.
pub fn badge(server: &Server, uid: &str, p: &Palette) -> Option<El> {
    let held = server.timeout_of(uid)?;
    Some(
        icon(&icons::CLOCK, 15.0)
            .color(p.warn)
            .key(format!("timed-out-{uid}"))
            .label("Timed out")
            .help(format!("Timed out for another {}", held.left())),
    )
}

/// Over the message box while you're timed out: how much longer, and why.
pub fn notice(server: &Server, p: &Palette) -> Option<El> {
    let own = server.timeouts.own.as_ref()?;
    let title = format!("You're timed out for another {}", own.left());
    let mut words = col()
        .grow(1.0)
        .shrink()
        .gap(3.0)
        .child(text(title.clone()).font(theme::BODY_STRONG).color(p.text).w_full().wrap())
        .child(
            text("You can read and listen here, but not take part. Direct messages still work.")
                .font(theme::LABEL)
                .color(p.muted)
                .w_full()
                .wrap(),
        );
    if !own.reason.is_empty() {
        debug_assert!(own.reason.chars().count() <= MAX_REASON_CHARS);
        words = words.child(
            text(format!("Reason: {}", own.reason))
                .key("chat/timed-out/reason")
                .font(theme::LABEL)
                .color(p.text)
                .w_full()
                .wrap()
                .selectable(true),
        );
    }
    Some(
        row().w_full().px(16.0).pb(8.0).child(
            row()
                .key("chat/timed-out")
                .role("status")
                .label(title)
                .w_full()
                .px(14.0)
                .py(10.0)
                .gap(12.0)
                .radius(10.0)
                .fill(p.surface)
                .child(icon(&icons::CLOCK, 20.0).color(p.warn))
                .child(words),
        ),
    )
}

/// In the voice panel, in place of the camera and screen buttons: nobody hears or sees you.
pub fn call_note(s: &State, p: &Palette) -> Option<El> {
    let own = s.call_timeout()?;
    let left = own.left();
    Some(
        row()
            .key("me/timed-out")
            .role("status")
            .label(format!("Listening only: you're timed out for another {left}"))
            .w_full()
            .px(6.0)
            .gap(8.0)
            .center_y()
            .child(icon(&icons::CLOCK, 18.0).color(p.warn))
            .child(
                col()
                    .grow(1.0)
                    .shrink()
                    .child(text("Listening only").font(theme::LABEL).color(p.warn).single_line())
                    .child(text(format!("Timed out for {left}")).font(theme::LABEL).color(p.faint).truncate_fade()),
            ),
    )
}
