//! What's shown while the person waits for a file to be read or a picture to be made ready.

use rune::{El, Transition, row, spacer, text};

use super::widgets::{Kind, button, dialog, dimmed};
use crate::state::State;
use crate::theme::{self, Palette};

/// Says what's being waited for, over everything else. Only once it takes a moment, so it doesn't
/// flash for a small picture.
pub fn overlay(s: &State, p: &Palette) -> Option<El> {
    let waiting = s.waiting.as_ref()?;
    let cancel = |s: &mut State| s.waiting = None;
    let card = dialog("waiting", waiting.what, 340.0, cancel, p)
        // Pressing outside it isn't a decision to stop.
        .modal(false, cancel)
        .child(
            row()
                .w_full()
                .gap(8.0)
                .center_y()
                .child(text(waiting.what).font(theme::BODY).color(p.text))
                .child(spacer())
                .child(button("waiting/cancel", "Cancel", Kind::Ghost, p).on_press(cancel)),
        );
    // What's under it can't be pressed from the start.
    Some(dimmed("waiting/scrim", 0.5, card).transition(Transition::opacity()).enter_delay(0.25))
}
