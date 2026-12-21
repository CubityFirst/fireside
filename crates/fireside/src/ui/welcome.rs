//! "What do you want to be known as?", asked on a browser's first visit (see `crate::welcome`).

use rune::{El, col, edit_access_opt, el, row, text};

use super::widgets::{Kind, button, input, separator};
use crate::state::State;
use crate::theme::{self, Palette};
use crate::welcome::{INPUT, Welcome};

pub fn page(w: &Welcome, p: &Palette) -> El {
    let field = input(&w.name, INPUT, "Your name", "Your name", p)
        .grow(1.0)
        .h(44.0)
        .on_edit_opt(edit_access_opt(|s: &mut State| s.welcome.as_mut().map(|w| &mut w.name)))
        .on_submit(|s: &mut State, _| s.submit_welcome());
    let go = button("welcome/continue", "Continue", Kind::Primary, p)
        .h(44.0)
        .px(22.0)
        .on_press(|s: &mut State| s.submit_welcome());

    let mut card = col()
        .key("welcome")
        .w(500.0)
        .gap(14.0)
        .padding(28.0)
        .radius(16.0)
        .fill(p.sidebar)
        .child(text("What do you want to be known as?").font(theme::HERO).color(p.text))
        .child(
            text("This is the name people see beside your messages and in voice. You can change it any time in Settings.")
                .font(theme::BODY)
                .color(p.muted)
                .w_full()
                .wrap(),
        )
        .child(row().w_full().gap(8.0).child(field).child(go));
    if let Some(err) = &w.error {
        card = card.child(text(err.clone()).font(theme::LABEL).color(p.danger).w_full().wrap());
    }
    card = card.child(separator(p)).child(
        row()
            .w_full()
            .gap(12.0)
            .center_y()
            .child(
                text("Your identity lives in this browser, not in an account. Used Fireside before?")
                    .font(theme::LABEL)
                    .color(p.faint)
                    .grow(1.0)
                    .shrink()
                    .wrap(),
            )
            .child(
                button("welcome/import", "Import an identity", Kind::Ghost, p)
                    .on_press(|s: &mut State| s.welcome_import()),
            ),
    );
    col()
        .key("welcome/page")
        .w_full()
        .h_full()
        .center()
        .gap(20.0)
        .fill(p.bg)
        .child(brand(p))
        .child(card)
}

/// The ember and name, as on the loading page the site shows while the app downloads.
fn brand(p: &Palette) -> El {
    row()
        .gap(10.0)
        .center_y()
        .child(el().size(12.0, 12.0).radius(6.0).fill(p.accent))
        .child(text("Fireside").font(theme::TITLE).color(p.muted).single_line())
}
